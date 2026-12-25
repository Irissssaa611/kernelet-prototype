# Kernelet buffers

An asynchronous request needs storage that the device can access and that remains allocated until the device finishes. In the kernelet, OSTD already provides the owners of such storage, `DmaCoherent` and `DmaStream<D>`, and frontends keep using them. A DMA object cannot itself travel in a request, however, for three reasons:

| Obstacle | Consequence |
|---|---|
| **The host has no such type.** `DmaStream` is defined in vOSTD, which exists only in the image. | The host build could not compile a protocol definition that names it. |
| **The host cannot use the kernelet’s `Arc`.** An `Arc<DmaStream>` is an object in the kernelet’s heap, in a layout that the image’s build chose. | The backend can neither read it nor drop it, so shared ownership cannot simply extend across the boundary. |
| **Only the backend knows when it is done.** Host access ends when the backend’s I/O ends, which can be long after its handler returns. | The framework cannot decide on the backend’s behalf when a buffer may be released; the backend must say so. |

TypedIO therefore adds one buffer type of its own. A **kernelet buffer**, `KletBuf<A>`, is the right to access one byte range of a kernelet’s DMA storage. It is not the storage: the DMA object stays with the frontend, and the `KletBuf` is what the frontend sends. The name states where a buffer comes from: every `KletBuf` is created in a kernelet, from storage that the kernelet owns. The type is defined in the [TypedIO core crate](protocols-and-messages.md), so both builds have it.

The frontend creates a buffer and moves it into a request. The backend receives it with the request and owns it from then on, as an ordinary Rust value that is not tied to the request: the backend can take it out of the message, hand it to a Linux adapter, or keep it after it has replied. When the backend is done with the buffer, it drops it, which is called **returning** the buffer. The storage stays allocated from submission until the kernelet has processed the return, whatever the frontend does with its own handles meanwhile.

Two kinds of backend need a buffer that is not tied to its request:

- **A backend that divides the work.** A safe backend chooses the operation, the device range, and the buffers, and hands exactly those buffers to a Linux adapter. It can spread the buffers of one request over several Linux operations, or combine the buffers of several requests in one.
- **A backend that keeps buffers.** A device can accept buffers in advance and use them later, as a network receiver does, without holding one outstanding request for each buffer.

<div class="background">

**Memory: DMA storage lifetime.** Retaining or pinning pages keeps their storage available, whereas Rust `Pin` restricts object movement; neither guarantees exclusive access or device completion. A bounce buffer is separate storage used when direct device access is unsuitable. See [Linux's DMA guide](https://docs.kernel.org/6.12/core-api/dma-api-howto.html) and [user-page pinning](https://docs.kernel.org/6.12/core-api/pin_user_pages.html).

</div>

<div class="background">

**OSTD: DMA allocation and synchronization.** `DmaCoherent::alloc` and `DmaStream<D>::alloc` allocate DMA storage. `DmaStream<D>::map` takes ownership of an existing `USegment`, a contiguous run of untyped frames: bytes that may change through userspace or devices, rather than typed kernel objects. Keeping this storage allocated prevents its reuse for typed objects.

Streaming buffers require `sync_to_device` before device reads and `sync_from_device` after device writes. Their sealed direction types—implementable only by OSTD—are `ToDevice`, `FromDevice`, and `FromAndToDevice` (the default); they restrict permitted CPU access and synchronization. The zeroing `alloc` constructor requires a CPU-writable direction, so it is unavailable for `FromDevice`; `map` can use that direction.

Both DMA types release their mappings on drop. Their byte-access APIs permit concurrent access without providing ordinary Rust references to the bytes. See the inspected [coherent DMA API](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/mm/dma/dma_coherent.rs), [streaming DMA API](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/mm/dma/dma_stream.rs), [slice API](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/libs/aster-util/src/mem_obj_slice.rs), and [memory-access contract](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/mm/io/mod.rs).

</div>

## The `KletBuf` type

The parameter `A` states the access that the buffer’s owner has: `Readable` or `Writable`. A disk read sends a `KletBuf<Writable>`, because the host writes the data into it; a disk write sends a `KletBuf<Readable>`. A `KletBuf` is neither `Copy` nor `Clone`, so it has one owner at any time.

*Proposed `KletBuf` API. The type and its access markers are common to both builds. The constructors exist only in the image, and the byte-access methods only in the host. `Permits<A>` is a sealed trait that relates OSTD’s DMA directions to the two kinds of access.*

```rust
/// The right to access one byte range of a kernelet's DMA storage.
/// The storage stays allocated until the host has returned the buffer.
pub struct KletBuf<A: Access> { /* private */ }

/// A kind of access. Sealed: only `Readable` and `Writable` implement it.
pub trait Access: Sealed {}

/// The owner may read the bytes: the device consumes data.
pub enum Readable {}

/// The owner may write the bytes: the device produces data.
pub enum Writable {}

impl<A: Access> KletBuf<A> {
    /// Returns the length of the range in bytes.
    pub fn len(&self) -> usize;
}

// In the image: created from a DMA object that the frontend keeps.
impl<A: Access> KletBuf<A> {
    /// Lends `range` of `dma` for access `A`, sharing ownership of `dma`.
    /// Fails if `range` is empty or out of bounds. Does not sleep or allocate.
    pub fn new<D: Permits<A>>(dma: &Arc<DmaStream<D>>, range: Range<usize>)
        -> Result<Self, BufferError>;

    /// As `new`, for coherent storage, which permits both kinds of access.
    pub fn from_coherent(dma: &Arc<DmaCoherent>, range: Range<usize>)
        -> Result<Self, BufferError>;
}

// In the host: owned by the backend. Dropping a buffer returns it to the
// kernelet; the drop neither sleeps nor allocates.
impl KletBuf<Readable> {
    /// Copies bytes out of the buffer, starting at `offset`.
    pub fn read_bytes(&self, offset: usize, destination: &mut [u8])
        -> Result<(), BufferError>;
}

impl KletBuf<Writable> {
    /// Copies bytes into the buffer, starting at `offset`.
    pub fn write_bytes(&self, offset: usize, source: &[u8])
        -> Result<(), BufferError>;
}
```

The bound `D: Permits<A>` turns a direction mismatch into a compile error. A `DmaStream<ToDevice>` can produce a `KletBuf<Readable>` but not a `KletBuf<Writable>`, and a `DmaStream<FromDevice>` the reverse. The bidirectional `DmaStream` that Asterinas BIOs hold can produce either, as can a coherent buffer, which has no direction parameter.

The host side offers copies, not slices: the bytes can change under the backend at any time, as [Synchronization and host access](#synchronization-and-host-access) explains. For the same reason a host `KletBuf` is `Send` and `Sync`: several contexts can copy through one buffer at once. A backend that must pass the bytes to Linux without copying moves the buffer into a trusted Linux adapter, which alone can reach the pages behind it.

<div class="background">

**Asterinas: block-I/O requests.** An Asterinas block-I/O request (BIO) groups an operation and its buffer segments. A `BioSegment` wraps a DMA-buffer range; a `SubmittedBio` owns the submitted request and reports its final status through `complete`. These are frontend objects, separate from Linux’s `bio` objects. See Asterinas’s [BIO types](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/comps/block/src/bio.rs).

</div>

The block frontend creates its buffers from the bidirectional `Slice<Arc<DmaStream>>` that each `BioSegment` already holds. The current block interface is thus preserved, and no payload moves to new storage.

*Proposed frontend use of existing OSTD constructors. `buffer` is a `USegment` of at least 4 KiB; the selected vOSTD service accesses coherent memory. The request reuses the allocation; `frontend` is the initialized driver from the overview.*

```rust
let dma: Arc<DmaStream> = Arc::new(DmaStream::map(buffer, true)?); // Bidirectional by default.
let request = BlockRequest::Read {
    sector,
    buffers: [KletBuf::new(&dma, 0..4096)?].try_into()?,
};
let reply = wait_reply(frontend.submit(request)?)?;
if reply.status == BlockStatus::Success {
    // A block backend returns its buffers before it replies, so host access
    // to the buffer has ended.
    dma.sync_from_device(0..4096)?;
    // Read the result through dma.reader().
}
```

A caller needing new storage can use `DmaStream::alloc` or, for a protocol accepting coherent buffers, `DmaCoherent::alloc`. A frontend with an existing `BioSegment` creates a `KletBuf` from the segment’s DMA slice without allocating or mapping again. Unlike `Slice::new`, which panics on an invalid range, `KletBuf::new` returns an error.

## Buffer slots

While the host holds a buffer, two things must not happen. The kernelet must not free the storage or reuse it for typed objects, or the host’s writes would corrupt them. And the host must not free the kernelet’s memory, even after the kernelet has stopped, or the backend would access freed memory. Each side prevents its own half of this with a record that only it can release. The two records are the halves of a **buffer slot**.

A queue has a fixed number of buffer slots. The frontend sets the number when it [opens the queue](discovery-and-configuration.md), and both sides allocate their halves then. A buffer occupies one slot from submission until release, and the slot’s number identifies the buffer across the boundary.

| | Kernelet half | Host half |
|---|---|---|
| **Holds** | The **pending reference**: the `Arc` clone of the DMA object, which vOSTD moves out of the frontend’s `KletBuf` at submission | The **lease**: the byte range, the access, and a hold on the kernelet’s memory |
| **Prevents** | The kernelet from freeing the storage or giving it another type | The host from freeing the kernelet’s memory |
| **Reached by** | vOSTD only; safe kernelet code cannot touch it | The backend’s `KletBuf`, which is a pointer to it |
| **Released by** | vOSTD, when it processes the buffer’s return | The drop of the backend’s `KletBuf` |
| **A `KletBuf` is** | The `Arc` clone and the range, before submission. Dropping it drops the clone and tells the host nothing, because nothing has been lent yet | A pointer to the host half, from acceptance on. Dropping it returns the buffer |

`KletBuf` is thus one name with two implementations. The core crate selects one of them when it is built, so the two never meet in one program.

Slots make the cost of a buffer small and fixed:

- **One pointer in a host message.** `len`, the byte copies, and the drop all work through the pointer to the host half. The drop finds the queue from the slot, which is a part of the host’s record of the queue, so a `KletBuf` carries no reference to its queue.
- **No allocation after the queue is opened.** Accepting a buffer fills a slot, and returning one writes the slot’s number into storage reserved with the slot. A drop therefore never fails or waits, in whatever context it runs.
- **A bound on what a backend can hold.** When too few slots are free, `try_submit` rejects a request that carries buffers with `WouldBlock`, as it does when the queue is full. A request with more buffers than the queue has slots could never be accepted, so `try_submit` rejects it with a permanent error instead. Releasing a buffer frees its slot, and the queue reports that as the [`CAPACITY_AVAILABLE` event](interrupts.md#binding-a-queue-to-an-irq-line), as it does when a consumed completion makes room for a request.

The host’s record of a queue stays allocated while any of its slots is occupied, even after the frontend has closed the queue or the kernelet has stopped.

The host keeps no registry of DMA objects. Every frame that a kernelet can allocate, and so all its DMA storage, lies in its [grant](../design/the-kernelet-abi.md#the-grant-and-the-direct-map), one range of host kernel addresses whose size is fixed when the kernelet is created. A buffer’s descriptor therefore names the bytes by their address in the grant, and the host has only to check that the range lies inside the grant of the submitting kernelet. It also checks the slot’s number: the number must be in range for the queue, and the host half of that slot must be free. A lease holds the grant’s pages together with their mapping in the host, so the backend’s copies work through the same addresses after the kernelet has stopped. These checks protect the host and the other sandboxes from a fault in vOSTD, as the endovisor’s [grant check](../design/tenant-memory-on-linux-page-tables.md#the-four-edits) does for page mappings. Whether the range is DMA storage that the frontend may lend is the kernelet’s own concern, and `KletBuf::new` settles it there, in vOSTD. Allocating or mapping a DMA object thus needs no host call, and the host has nothing to unregister when the object is freed.

## The life of a buffer

A buffer lives through six steps.

1. **Creation, in the kernelet.** `KletBuf::new` checks the range and clones the `Arc` of the DMA object. Nothing has crossed yet; dropping the buffer now only drops that clone.
2. **Submission.** `try_submit` consumes the request. For each buffer in it, vOSTD takes a free slot, moves the `Arc` clone into the slot’s kernelet half, and writes a descriptor into the wire form: the address of the range in the grant, the access, and the slot’s number. The frontend’s `KletBuf` ends here, and its destructor does not run.
3. **Acceptance, in the host.** The host framework checks that the range lies inside the grant of the submitting kernelet, and that the named slot exists and its host half is free. It then fills the host half with the lease, charges the lease to the instance’s quota, and builds the backend’s `KletBuf`. If any of this fails, the framework rolls back, and `try_submit` returns the original request with its buffers intact.
4. **Use.** The backend owns the buffer. It can copy bytes, move the buffer out of the request, keep it in a structure of its own, or hand it to a Linux adapter, for as long as it needs, whether or not the request has completed.
5. **Return, in the host.** When the backend drops the `KletBuf`, its destructor runs in the backend’s Linux context. The destructor is host framework code and touches only host memory: it ends the lease, publishes a **return record**, which is the slot’s number, in the queue, and signals the queue’s IRQ line. It cannot touch the DMA object in the kernelet’s heap.
6. **Release, in the kernelet.** The frontend services the queue by calling `try_pop_completion`, and it may call `cancel`. Each of these calls also processes the return records that the host has published so far: vOSTD, running on a carrier, drops the pending reference and frees the slot. Only this step touches the kernelet’s heap.

Each side thus releases its own half, and an `Arc` never leaves the kernelet. If the driver still holds its own `Arc`, as it usually does to read the result, step 6 only decrements the count. If the pending reference was the last one, the DMA object’s destructor runs there, as vOSTD code. Servicing a queue must not sleep, so vOSTD defers that destructor to a worker if it cannot run without sleeping.

If the kernelet stops before step 6, nothing in the image runs: its heap is abandoned as a whole, and the host’s lease alone keeps the grant allocated until the backend drops the buffer. The [lifetime section](lifetime-and-resource-bounds.md) gives the complete rules for early drop and instance death.

Four rules follow from these steps:

- **A buffer and its request end separately.** Finishing a request does not return a buffer that the backend has taken out of it, and returning a buffer does not finish its request. A reply alone therefore does not tell a frontend that host access to the request’s buffers has ended. Whether it does is a rule of the device’s protocol. The [block protocol](block.md) requires its backend to return every buffer before it replies, so host access has ended by the time a block frontend sees the reply. A backend that kept writing after its reply could corrupt the data of that kernelet’s I/O, but not memory safety: the bytes are untyped, they stay allocated until the buffer is released, and the kernelet reads them only through OSTD’s byte-access APIs, which assume nothing about concurrent changes.
- **A request finished whole returns its buffers.** `AcceptedRequest::finish` drops the message before it queues the reply. A backend that never takes a buffer out of its request therefore returns every buffer before the reply, and has no release step that it could omit.
- **Nothing takes a buffer away.** The framework never withdraws a buffer from a backend or an adapter that holds it, whether on completion of its request, cancellation, timeout, or kernelet death. A host `KletBuf` therefore needs no liveness check, and dropping it is the only way to end host access.
- **A leaked buffer is safe but not free.** Rust lets safe code forget a value. If a faulty backend forgets a `KletBuf`, the storage stays allocated and charged, and its slot stays occupied. The frontend can then submit fewer buffers, but no memory is misused.

The initial design carries buffers in one direction only: from a kernelet to the host, in requests. A buffer cannot travel in a reply or to another kernelet, because importing another instance’s DMA storage would need a separate lifetime and mapping contract. Peer transfer is supported for host-owned pipe endpoints instead.

## Synchronization and host access

The baseline is Asterinas/OSTD [revision `ab9a4cfdc726263b3f41ccea0337633e24b443fc`](https://github.com/asterinas/asterinas/tree/ab9a4cfdc726263b3f41ccea0337633e24b443fc), vOSTD’s documented API reference. Its DMA module and TypedIO retention hooks are proposed additions to vOSTD.

The initial vOSTD implementation uses coherent grant-backed storage: the CPU-visible and service-visible bytes are the same allocation. `map` retains an existing supported segment; `alloc` obtains supported storage. Unsupported backing is rejected during preparation, allowing the frontend to copy into a supported DMA buffer. The caller’s `is_cache_coherent` argument cannot authorize an unsafe mapping: vOSTD must establish the actual access properties. DMA preparation requires interrupts enabled under the existing OSTD contract; drivers prepare buffers before entering the non-sleeping submission path.

The frontend keeps the usual streaming synchronization sequence: `sync_to_device` before submitting a write, and `sync_from_device` after read completion and before CPU consumption. These calls need no cache maintenance for the initial coherent storage, but do not replace queue publication ordering or waiting for completion. Coherent buffers omit these calls. Neither API promises that other aliases have stopped accessing the bytes.

OSTD can also maintain separate CPU-visible and device-visible storage. Supporting that configuration later must preserve its synchronization semantics: the host accesses the device-visible storage, and the stream’s sync methods transfer data as required. Selecting the CPU-visible storage merely because it is easier to access would bypass that contract. A separate Linux-side bounce buffer is the host adapter’s responsibility. Its read *copy-back* must finish copying data into the buffer’s range before the adapter returns the buffer.

<div class="background">

**Compilers: opaque byte copies.** Ordinary Rust loads and stores assume its aliasing and data-race rules hold. An *opaque copy* uses an assembly routine to access concurrently mutable bytes without creating Rust references to them or letting the compiler replace those accesses with ordinary loads and stores. This technique does not by itself establish compatibility with other concurrent access methods.

</div>

Reusing OSTD DMA types does not by itself make arbitrary Linux CPU accesses safe. TypedIO adds a trusted host byte-access adapter using bounded opaque copies compatible with vOSTD’s assembly-copy model. Safe host APIs expose copying operations, not slices into shared storage. Host parsers validate private snapshots of control data; mutable payload bytes never become unchecked addresses or allocation lengths. Cloned frames, userspace mappings, or pooled aliases may corrupt a faulty frontend’s I/O, but must not induce host Rust undefined behavior.

Direct hardware DMA is allowed only through an audited target whose entire data path preserves this access model; other targets use host-private bounce buffers. The Linux adapter performs any physical-device DMA mapping separately: vOSTD preparing a buffer for a TypedIO service does not prove that a particular Linux device can access it directly. Application memory initially enters through existing `VmReader`/`VmWriter` copying or owned untyped frames; neither an arbitrary userspace address nor a `Vec<u8>` becomes a DMA resource automatically.
