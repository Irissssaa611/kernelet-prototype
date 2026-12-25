# Kernelet buffers

TypedIO requires a new vOSTD implementation of DMA storage. The current `vostd/src/mm/dma.rs` is a stub: `DmaStream` cannot be constructed, and its allocation and mapping methods return `AccessDenied`. Native OSTD provides streaming and coherent DMA objects, but those implementations are not the kernelet’s device backend. The interfaces below describe the proposed grant-backed implementation.

A **kernelet buffer**, `KletBuf<A>`, grants bounded host access to bytes in untyped kernelet frames. The image creates it from a DMA object and sends it in a request. The host receives its own representation, backed by Linux page references. Neither the DMA object nor its destructor crosses the boundary.

The backend can move a buffer into a Linux adapter or retain it after finishing its request. Dropping the host `KletBuf` **returns** the buffer: host access ends and the framework publishes a return record. The image later processes that record and **releases** its pending frame references. Request completion and buffer return are separate events.

<div class="background">

**Memory: two reference counts.** A vOSTD frame reference keeps a sandbox frame in its current use, such as untyped I/O storage. A Linux page reference keeps the physical page allocated. Neither provides exclusive access to bytes. A Linux page reference also does not preserve the sandbox virtual address that once mapped the page. TypedIO needs both counts while a kernelet is alive and only the Linux count after its address space and heap have been discarded.

</div>

The proposed DMA module mirrors OSTD’s public `DmaStream<D>` and `DmaCoherent` APIs over `USegment`, a reference-counted segment of untyped frames. Contiguity here means consecutive sandbox page addresses; the corresponding Linux pages may be physically scattered. `alloc_uninit` obtains frames, `alloc` also zeroes them, and the streaming `map` constructor takes an existing segment. The module provides `reader`, `writer`, `sync_to_device`, `sync_from_device`, `paddr`, `daddr` and `size` with the same direction and range rules as OSTD. No IOMMU mapping or image-side bounce allocation is needed: the TypedIO device accesses the same grant pages through host CPU or Linux I/O interfaces.

<div class="background">

**OSTD: DMA directions.** Direct memory access (DMA) lets a device access memory without a CPU payload copy. OSTD’s `ToDevice`, `FromDevice` and `FromAndToDevice` types describe the direction from the device’s perspective. `ToDevice` permits CPU writes and device reads; `FromDevice` permits device writes and CPU reads. Streaming buffers expose synchronization methods; coherent buffers need no explicit cache synchronization. The TypedIO profile preserves these APIs even though its service boundary is not a physical DMA mapping.

</div>

## The `KletBuf` type

The access parameter is `Readable` when the host may read the bytes and `Writable` when the host may write them. A disk read therefore carries `KletBuf<Writable>`. A buffer is neither `Copy` nor `Clone`; transferring it moves one capability, without revoking other aliases to the bytes.

*Proposed API. `Access` is sealed to `Readable` and `Writable`; `Permits<A>` is a sealed relation between DMA direction and host access. `BufferError` reports an empty or invalid construction range, arithmetic overflow, unsupported backing, or an out-of-bounds copy.*

```rust
pub struct KletBuf<A: Access> { /* side-specific private state */ }
pub trait Access: Sealed {}
pub enum Readable {}
pub enum Writable {}

impl<A: Access> KletBuf<A> {
    pub fn len(&self) -> usize;
}

// Image half only.
impl<A: Access> KletBuf<A> {
    pub fn new<D: Permits<A>>(dma: &DmaStream<D>, range: Range<usize>)
        -> Result<Self, BufferError>;
    pub fn from_coherent(dma: &DmaCoherent, range: Range<usize>)
        -> Result<Self, BufferError>;
}

// Host half only.
impl KletBuf<Readable> {
    pub fn read_bytes(&self, offset: usize, destination: &mut [u8])
        -> Result<(), BufferError>;
}
impl KletBuf<Writable> {
    pub fn write_bytes(&self, offset: usize, source: &[u8])
        -> Result<(), BufferError>;
}
```

The image representation holds a cloned `USegment` covering the range, a byte offset and a byte length. Construction checks the nonempty range before cloning frame references and performs no payload copy. `ToDevice` permits `Readable`, `FromDevice` permits `Writable`, and `FromAndToDevice` and coherent storage permit either. The pending reference established at submission is another segment clone, not shared ownership of the DMA object. Cloning or dropping a segment visits its frames, so the cost is bounded by the number of covered pages rather than constant.

The host representation is one pointer to the queue slot’s host half. `read_bytes` and `write_bytes` check `offset + length` for overflow and bounds before copying. A zero-length copy at any offset through `len()` succeeds; an invalid range changes no destination bytes. The retained page list makes an in-range copy independent of sandbox liveness. These copies do not sleep or allocate, expose no slice into shared storage, and must copy the entire checked range. They do not promise an atomic snapshot against concurrent writers.

`Send` relies on independently retained pages. `Sync` additionally requires the byte-copy implementation and slot bookkeeping to support concurrent calls under the [access contract](#synchronization-and-host-access). A trusted Linux adapter obtains the page list through a sealed or crate-private accessor; safe backends cannot turn the original sandbox address into a host pointer.

<div class="background">

**Asterinas: BIO storage.** A block-I/O request (BIO) groups an operation and buffer segments. The current `BioSegment` contains `Slice<DmaBuffer<FromAndToDevice>>`, exposed by `dma_slice()`. `DmaBuffer` has `Direct`, `Pooled` and `Arena` variants. `SubmittedBio` owns the submitted request until the frontend calls `complete`. These image objects are distinct from Linux I/O records.

</div>

The frontend must export the exact range of each DMA slice. For direct storage, it adds the slice offset to the stream’s range. For pooled storage, it also includes the suballocation offset within its backing page. For arena storage, it includes the arena’s page offset within the backing stream. Every addition and range check occurs before obtaining the covering frame references; the byte offset within the first retained page remains part of the capability.

The present pool APIs do not provide one export operation covering all three variants. The implementation must supply a trusted retained-range path for them without teaching vOSTD about BIOs or fabricating ownership from an unchecked `daddr()`. The public DMA API remains compatible with existing callers; the exact pool-export API is still an integration detail. Until it exists, the plain `DmaStream` constructor above is not sufficient to implement every BIO conversion.

Frame retention prevents freeing and retyping the backing frames. It does **not** keep a pool range allocated: dropping a `DmaSegment` or `DmaArena` returns that subrange to its pool even when another frame reference exists. The block frontend therefore keeps the `SubmittedBio` in its pending table until completion, and the block backend ends all buffer access before completing it. Those two rules prevent the kernelet’s later I/O from reusing the range prematurely. Retaining frames alone establishes no such I/O ordering guarantee.

## Buffer slots

A **buffer slot** is a pair of records, one in the image and one in the host, reserved when a queue opens. The image half holds pending frame references. The host half holds a **lease**: Linux page pointers, page count, first-page offset, byte length, access mode and a queue back-reference. Its page-pointer array has `max_buffer_pages` entries, reserved at queue opening. The queue also reserves one return-record position per slot.

The image encoder reserves a free slot and stores a segment clone before entering the host. Too few currently free slots produces `WouldBlock`; a request needing more slots than the queue has, or a buffer exceeding its page limit, is permanently too large. Overlapping ranges may occupy distinct slots. Reusing an occupied slot, including naming it twice in one request, is invalid.

The [grant](../design/the-kernelet-abi.md#the-grant-and-the-direct-map) is a reserved maximum address range with a permanently backed metadata prefix and individually backed data pages. Ballooning changes which data pages are backed. A descriptor inside the maximum range can still name metadata, a hole, a page being assigned, or a page being reclaimed.

Host acceptance checks nonzero length, checked end-address arithmetic, the data-range bounds, the page limit and the slot state. It resolves every covered page through the instance’s private page array. The existing `klet_grant_data_page` in `endovisor/sandbox.c` rejects invalid entries but returns only a borrowed pointer. TypedIO’s C pin helper must acquire a Linux reference to each resolved page while synchronized against reclaim sealing, page release and teardown. Failure on any page releases all references acquired for that provisional lease and rejects the transaction.

That synchronization is an implementation prerequisite. The current reclaim path in `endovisor/balloon.c` uses atomic sealing and a worker; it does not already supply a lock that makes an arbitrary lookup followed by `get_page` safe. The pin helper and the paths that seal or release pages must share an exclusion rule. No queue lock may be held across a sleeping operation or backend call.

After acceptance, all host byte access walks the retained page pointers, using Linux’s direct mapping or `kmap_local_page` for each page. The host never re-resolves a lease through the grant address or follows a page’s backlink into grant metadata. Ballooning and teardown may remove grant mappings and release their page references; the lease retains its own references and continues to access the same pages.

<div class="background">

**Linux: local page mappings.** `kmap_local_page` gives the calling context a temporary address for a page it already owns or retains. The caller uses the address locally and unmaps it before returning; it does not store that temporary address in the lease. Linux I/O adapters can use the retained page pointers directly to describe scatter/gather ranges.

</div>

Returning a buffer drops the lease’s page references, marks its host half free, publishes its slot number and latches `BUFFER_RETURNED`. The path may run in a Linux I/O completion interrupt, so it neither sleeps nor allocates and uses locks that save and disable local hardware interrupts. The image cannot reuse the slot until it processes the return and drops the pending segment. Host admission must also account for pending returns: an untrusted submission must not turn a free lease record into permission to overflow the reserved return ring. Queue storage remains alive for requests, leases, unread results, return records and in-flight notification or cleanup operations, not just occupied slots.

## The life of a buffer

1. **Create.** The image constructor validates the DMA range and clones its covering frame references. Dropping this unsent value releases only those references.
2. **Prepare.** Encoding borrows the request, reserves slots and places independent segment clones in the image slot table. The original message still owns its buffers.
3. **Accept or roll back.** The host captures and validates the wire form, reserves request capacity and pins every page. Only a fully successful transaction becomes visible to the backend. Rejection drops provisional page references without return records; image rollback releases provisional slots and returns the original request intact.
4. **Use.** Acceptance commits slot ownership before inline dispatch. The image drops the original message after success. The backend or adapter may now retain each host buffer independently of the request.
5. **Return.** Host drop ends access, releases page references and publishes the slot number. Completion can happen separately. An unsplit `AcceptedRequest::finish` drops the message’s buffers before publishing its reply.
6. **Release.** For a live queue, `try_pop_completion` and `cancel` process bounded batches of returns and drop the image’s pending segments. Frame-reference drops are legal in interrupt context; there is no DMA-object destructor to defer.

An immediate host return can race the submission response. The image must serialize commit and return processing so that rollback never acts on an accepted slot and another request never takes the slot before the submitting transaction is resolved.

Dropping a queue with occupied slots transfers its image slot table to a global closed-queue list owned by the image half. vOSTD’s IRQ dispatch invokes that half’s return processing for closed queues only. Live queues remain the frontend’s responsibility. The cleanup route must survive removal of the frontend’s IRQ callback and remain armed while returns are outstanding.

If the kernelet dies, image destructors do not run. The host detaches delivery and eventually drops the grant’s references through ordinary teardown, without waiting for leases. Host buffers retain only their pages and host bookkeeping until they are dropped. [Lifetime and resource bounds](lifetime-and-resource-bounds.md) distinguishes those releases.

A completion generally says only that the request finished. A protocol can require all associated host access to end first, as Block does. Cancellation, timeout and sandbox death cannot forcibly revoke a buffer still owned by a backend or adapter. A forgotten buffer remains allocated and charged; it does not become safe to reuse merely because its request has ended.

## Synchronization and host access

The initial profile supports owned untyped grant data pages with coherent CPU access. Both values of the existing `is_cache_coherent` argument are supported: BIO and arena constructors currently pass `false`, but the argument does not select a noncoherent host or authorize arbitrary storage. vOSTD establishes that the backing is ordinary grant RAM. In this profile `paddr()` and `daddr()` name sandbox addresses; neither can be passed to a physical device as a DMA address.

Streaming synchronization methods validate their ranges and perform no cache maintenance in this profile. Frontends still call `sync_to_device` before a host read and `sync_from_device` after a host write completes. Publication ordering and completion observation remain necessary. DMA allocation and mapping keep OSTD’s requirement that virtual interrupts be enabled; creating a bounded capability from existing storage does not allocate.

A lease proves storage lifetime, not the soundness of every access method. vOSTD reuses OSTD’s VM I/O code, whose infallible copies use `volatile_copy_memory`; its contract leaves interaction with other kernel access methods unspecified. The initial implementation must audit a common host/image access contract covering copies, scalar accesses and atomic accesses before claiming that arbitrary overlapping aliases are sound. An assembly copy on the host alone does not settle that question. This is an unresolved soundness requirement for shared payload access, including direct file I/O.

Safe host APIs expose bounded copies and validate private snapshots of control data. They must never construct ordinary Rust references into concurrently mutable payload. Linux adapters must preserve that access contract and retain buffers until all Linux access has ended. The file adapter’s page-vector path and any physical DMA mapping need their own audit; preparing a vOSTD stream is not proof that every Linux file or device implementation can access those bytes safely.
