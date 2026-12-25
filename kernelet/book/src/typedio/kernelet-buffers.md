# Kernelet buffers

A **kernelet buffer**, `KletBuf<A>`, grants bounded host access to bytes in untyped kernelet frames. The image creates it from retained storage and sends it in a request. The host reconstructs its own representation backed by Linux page references. Neither a DMA object nor its destructor crosses the boundary.

The backend can move a buffer into a Linux adapter or retain it beyond request completion. Dropping the host `KletBuf` **returns** the buffer: host access ends and the framework publishes a slot-number record. The image later processes that record and **releases** its pending frame references. Completion and return are separate events.

<div class="background">

**Memory: two reference counts.** A vOSTD frame reference keeps a sandbox frame in its current use, such as untyped I/O storage. A Linux page reference keeps the physical page allocated. Neither provides exclusive byte access. A Linux reference also does not preserve the sandbox address that once mapped the page. TypedIO needs both counts while the kernelet lives and only the Linux count after its address space is discarded.

</div>

`vostd/src/mm/dma.rs` implements `DmaStream<D>` and `DmaCoherent` over `USegment`, a reference-counted segment of untyped frames. Consecutive sandbox addresses can correspond to scattered Linux pages. Allocation obtains grant frames; zeroing constructors initialize them, and streaming `map` retains an existing segment. The implementations provide direction-checked readers/writers, address and size traits, splitting, and synchronization range checks. No image-side hardware mapping or bounce buffer is involved.

<div class="background">

**OSTD: DMA directions.** Direct memory access (DMA) lets a device access memory without a CPU payload copy. `ToDevice` permits CPU writes and device reads; `FromDevice` permits device writes and CPU reads; `FromAndToDevice` permits both. Streaming APIs expose synchronization operations, while coherent storage needs no explicit cache synchronization. vOSTD preserves these interfaces for host access to ordinary grant RAM rather than a physical device mapping.

</div>

## The `KletBuf` type

`Readable` permits the host to read the bytes; `Writable` permits host writes. A disk read therefore carries `KletBuf<Writable>`. Buffers are neither `Copy` nor `Clone`. Moving one capability does not revoke other aliases to its bytes.

*Simplified from `typedio/core/src/image/buffer.rs` (`KletBuf`). Method bodies are omitted.*

```rust
impl<A: Access> KletBuf<A> {
    pub fn new<D: Permits<A>>(
        dma: &DmaStream<D>,
        range: Range<usize>,
    ) -> Result<Self, BufferError>;
    pub fn from_coherent(dma: &DmaCoherent, range: Range<usize>)
        -> Result<Self, BufferError>;
    pub fn from_segment(segment: &USegment, range: Range<usize>)
        -> Result<Self, BufferError>;
    pub fn from_owned_segment(segment: USegment, range: Range<usize>)
        -> Result<Self, BufferError>;
    pub fn len(&self) -> usize;
    pub fn is_empty(&self) -> bool;
}
```

`Access` is sealed to the two host access modes. `Permits<A>` is the sealed relation between DMA direction and host access: `ToDevice` permits `Readable`, `FromDevice` permits `Writable`, and bidirectional or coherent storage permits either. `BufferError` aliases `TransferError`; invalid construction ranges report `Invalid`.

The image value owns the covering `USegment`, an offset into its first page, and a nonzero byte length. Borrowing constructors validate the range and clone only covering frame references, without copying payload. `from_owned_segment` instead consumes already retained covering frames; the range must begin in the first page and end in the last. `is_empty()` is always false. Segment clone/drop costs scale with covered pages.

*Simplified from `typedio/core/src/host/buffer.rs` (`KletBuf`). Method bodies are omitted.*

```rust
impl KletBuf<Readable> {
    pub fn read_bytes(&self, offset: usize, destination: &mut [u8])
        -> Result<(), BufferError>;
}
impl KletBuf<Writable> {
    pub fn write_bytes(&self, offset: usize, source: &[u8])
        -> Result<(), BufferError>;
}
```

The host value is a pointer to a preallocated queue slot. Copy methods validate the complete range before changing bytes; a zero-length copy through offset `len()` succeeds. They walk retained pages without allocation or sleeping and expose no Rust slice into shared payload. Each page is locally mapped and copied with the C shim’s opaque `rep movsb`. Concurrent writers can change what a read observes; this is not an atomic snapshot. A crate-private accessor supplies page vectors only to trusted adapters.

<div class="background">

**Asterinas: BIO storage.** `BioSegment::dma_slice()` exposes `Slice<DmaBuffer<FromAndToDevice>>`. A `DmaBuffer` is `Direct`, `Pooled`, or `Arena`. `SubmittedBio` retains the request and its segments until completion. These image objects are distinct from Linux I/O records.

</div>

Under the `kernelet` feature, `DmaBuffer::retained_range` exports all three variants. Direct storage starts at the stream’s segment. Pooled storage includes `DmaSegment::storage()`’s suballocation offset; arena storage includes `DmaArena::backing()`’s page-range offset. The function adds the BIO slice range with checked arithmetic, rounds to covering pages, and returns those frames with a relative byte range. The block frontend passes that pair to `KletBuf::from_owned_segment` and retains the BIO separately.

Frame references prevent freeing or retyping the frames, but do not reserve a pool suballocation. Dropping the BIO could let the pool reuse its byte range while host I/O still runs. The frontend therefore retains the BIO until completion, and the Block adapter drops its buffers before completing it. Both rules are necessary.

## Buffer slots

A **buffer slot** has an image half containing pending frame references and a host half containing a **lease**: retained Linux page pointers, first-page offset, length, and queue ownership. Opening reserves each page-pointer array to `max_buffer_pages` and reserves return-ring capacity for every slot.

The image preflights total buffer count and page spans before reserving anything. Requests exceeding total capacity are invalid; currently occupied slots produce `WouldBlock`. Encoding labels each slot with its transaction number so rollback cannot remove another transaction’s references. Different slots may cover overlapping pages. A descriptor cannot use the same slot twice in one request.

The [grant](../design/the-kernelet-abi.md#the-grant-and-the-direct-map) contains a metadata prefix and individually backed data pages. An address inside its maximum extent can still name metadata, a hole, or an entry being assigned or reclaimed. `tio_c_grant_pin` validates nonzero length, checked bounds, and page count, then resolves pages through `klet_grant_data_page` under `grant_lock`. Reclaim uses the same lock when clearing page pointers and releasing grant references. A concurrent seal either causes rejection or leaves an already acquired lease reference protecting the page. Partial pin failure releases the references already acquired.

Host slot states are `Free`, `Provisional`, `Leased`, and `Returned`. Decode pins into `Provisional`; acceptance changes provisional slots to `Leased` together before dispatch. Rejection drops provisional leases directly to `Free`, without return records. Accepted buffer drop releases page references and changes the slot to `Returned`, appending its number to the preallocated ring and latching `BUFFER_RETURNED`. Only successful `POP` acknowledgement changes it back to `Free`. This last state prevents repeated reuse from overflowing the return ring.

All post-acceptance access walks stored page pointers. It neither re-resolves the sandbox address nor follows a page backlink into grant metadata. Teardown can remove grant mappings and release the grant’s own references independently.

<div class="background">

**Linux: local page mappings.** `kmap_local_page` temporarily maps a page retained by the caller. The caller uses the address locally and unmaps it before returning. The lease stores the page pointer, not this temporary mapping. Linux file adapters can describe the same pages directly with scatter/gather vectors.

</div>

Host return can run in a Linux completion interrupt. It allocates nothing and uses an IRQ-saving lock. The image processes at most 16 returns per `POP`, removes frame owners under its queue lock, and drops them after unlocking. Frame-reference release needs no sleeping DMA destructor. The host slot may already be acknowledged, but safe image code cannot reuse it before removing its pending owner.

## The life of a buffer

1. **Create.** Validate a nonempty range and retain its covering frames. Dropping an unsent value releases only those references.
2. **Prepare.** Borrow the request, reserve image slots, and clone independent pending frame references. The original message remains owned by its caller.
3. **Accept or roll back.** Capture metadata, reserve a request credit, and pin every host page. Failure rolls back both halves without a completion. Acceptance commits leases before backend dispatch.
4. **Use.** The image drops the original accepted message. The host backend or adapter owns each lease independently of the request’s completion right.
5. **Return.** Host buffer drop ends access and publishes the slot number. Finishing an unsplit `AcceptedRequest` drops its message before publishing a reply; split owners can have different lifetimes.
6. **Release.** A live queue drains returns through `try_pop_completion` or `cancel`. Each drain can release slots even without a completion.

Every opened image queue already has a registry entry and cleanup line. Queue drop closes host admission, moves notification to that cleanup line, and marks the image record closed without allocating. vOSTD invokes bounded closed-queue cleanup on device interrupts and timer ticks, independently of frontend callbacks. Once all host records drain, `RETIRE_QUEUE` releases the host registry entry and the image drops its retained queue state.

After sandbox death, image destructors need not run. The host disables delivery and drops grant references through ordinary teardown without waiting for accepted leases. Host buffers retain their pages and required bookkeeping until dropped. [Lifetime and resource bounds](lifetime-and-resource-bounds.md) distinguishes these releases and their costs.

**Current limitation.** There is no per-buffer return event exposed to drivers or compulsory recall. A generic reply, cancellation, timeout, or sandbox death cannot authorize reuse while an adapter still accesses bytes. Block provides quiescence through its adapter contract; a forgotten buffer remains retained and can prevent progress.

## Synchronization and host access

The implemented profile uses coherent, untyped grant RAM. Both values of the DMA coherence hint are accepted and do not change this backing. `paddr()` and `daddr()` name sandbox addresses, not physical-device DMA addresses. Streaming synchronization checks ranges and direction; it performs no cache maintenance. The block frontend calls `sync_to_device` before host reads and `sync_from_device` after host writes end.

**Current limitation.** Storage retention is implemented, but the complete cross-kernel byte-access audit is not. vOSTD reuses OSTD VM I/O, including volatile copies whose interaction with other kernel access methods is not fully specified. The host lease API uses opaque C byte copies and does not construct shared-payload Rust references. These choices do not by themselves prove compatibility with every guest scalar/atomic access, Linux filesystem path, physical DMA path, or instrumentation hook.

The file adapter passes leased pages directly to Linux and currently admits regular files and block devices without an audited-target allowlist. `O_DIRECT` and worker execution do not establish a common access contract. The [open question](open-questions.md#cross-kernel-byte-access) covers that contract and any required target restrictions or copying alternative; successful tests do not resolve it.
