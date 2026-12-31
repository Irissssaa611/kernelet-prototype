# 2026-11-08 TypedIO review draft

- Status: Under review
- Author(s): Irissssaa611
- Discussion: Review of the proposed queue, resource and device contracts.
- Affected chapters: [The kernelet ABI](../the-kernelet-abi.md), [Tasks and virtual CPUs](../tasks-and-virtual-cpus.md), [Stopping a kernelet](../stopping-a-kernelet.md), and [What vOSTD adds on top](../what-vostd-adds-on-top.md)
- Implementation or experiments: This draft predates the current TypedIO implementation. The design draws on a review of the existing code and the earlier [Kernelet Vsock experiment](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/book/src/design-proposals/2026-11-06-kernelet-vsock.md#profiling-and-the-reviewed-optimization)

> This page preserves the design as proposed for review. See [TypedIO](../../typedio/README.md) for the current implementation and interfaces.

## Summary

TypedIO is a proposed Rust interface for accessing devices and services provided by Linux. A kernelet needs a way to use those services safely even when an application stops waiting or the entire kernelet exits while Linux is still working.

A driver sends a typed request through a bounded queue and receives a result when the operation ends. For a [disk read](2026-12-18-typed-io-block.md), the host keeps the destination memory alive until the last write to it finishes. For a [vsock connection](2026-12-18-typed-io-vsock.md), two kernelets use queues to set up shared buffers, then exchange bytes directly.

This lets drivers share the code for finding devices, protecting memory and delivering results. It also gives connected applications a way to exchange data without asking Linux to process every send. The [implementation plan](#implementation-and-integration) describes how to test these guarantees and measure their cost. The [API reference](../../typedio-api/README.md) defines the proposed Rust interfaces.

## Problem and motivation

Kernelets need devices to run useful workloads: block storage for filesystems and vsocks for communication with host applications or other kernelets. Linux already provides the underlying devices and services. The missing piece is a common interface between a kernelet driver, the **frontend**, and a Linux-side service, the **backend**, covering discovery, configuration, data transfer, and completion.

### What VirtIO already provides

VirtIO is a natural candidate. It standardizes virtual devices across operating systems, and Asterinas already has [VirtIO drivers and queue support](https://github.com/asterinas/asterinas/tree/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/comps/virtio). Reusing them could reduce frontend work and preserve compatibility with existing backends.

> **VirtIO queues.** A [virtqueue](https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html) is a shared queue of buffer descriptors. Each descriptor specifies an address, a length and an access direction. The driver publishes requests and the backend reports which buffers the driver can reuse.

QEMU, the host process that manages a virtual machine, can process the queue itself or delegate it. During setup (the *control plane*), QEMU configures queue memory and notifications. For ordinary I/O (the *data plane*), [kernel vhost](https://github.com/torvalds/linux/blob/v6.12/drivers/vhost/Kconfig) uses a Linux worker configured through the [vhost interface](https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/vhost.h). [vhost-user](https://www.qemu.org/docs/master/interop/vhost-user.html#introduction) uses a separate host process that maps the same queue.

Both arrangements can bypass QEMU on ordinary I/O. A sleeping worker still needs a notification and CPU time to run. For two local kernelets the further question is whether a backend needs to handle each send once it has connected the peers.

Kernelets have safe Rust drivers, a trusted OS development framework and an existing [service interface to Linux](../the-kernelet-abi.md). Two properties of VirtIO matter for this choice.

- **VirtIO loses Rust's ownership and type contracts at the boundary.** A VirtIO block request is a binary operation description plus buffer descriptors; a descriptor's address and write flag do not express ownership of a Rust buffer. Safe Rust wrappers can enforce such contracts, but they must translate them into the separately specified protocol and reconstruct them at the backend.
- **VirtIO vsock routes packets through a device.** Even with an in-kernel backend, the sender prepares a packet for the device to process. Kernelets share a kernel address space. If the host grants a writer and a reader access to the same bounded buffer, the reader can consume published bytes directly. The [vsock proposal](2026-12-18-typed-io-vsock.md#established-io) examines what that change requires for flow control and wakeups.

### Design Goals and Requirements

**Device generality.** Support a broad range of virtual devices, including block, network, vsock, and filesystem devices, without being limited to VirtIO’s device types. Provide common mechanisms for discovery, configuration, data transfer, and notification that simplify both frontend and backend development. Each **device protocol** defines its operations, message formats, and execution/completion rules in Rust.

**Memory safety.** Support frontend and backend drivers written entirely in safe Rust, with only small additions to the trusted computing base (TCB), the code relied on for memory safety: minimal vOSTD extensions and a small host framework with audited Linux wrappers. This trusted code must retain and safely reclaim cross-boundary resources despite buggy, stalled, or terminated kernelets, without relying on their destructors or cooperation. Bound and account for retained resources, and reclaim them only after all accesses have ended.

**High performance.** Exploit the shared kernel address space and Rust’s safety guarantees to reduce data movement and coordination costs. Process backend I/O in the host kernel, and eliminate stream forwarding copies by sharing a kernel buffer directly between endpoints. Explore direct host page-cache access without adding a VM’s second address-translation layer, and avoid duplicate per-page metadata where host records can be reused. VMs also support [shared buffers](https://www.qemu.org/docs/master/system/devices/ivshmem.html), and [virtiofs direct access (DAX)](https://virtio-fs.gitlab.io/) exposes host-cached file data; evaluate TypedIO against these mechanisms and in-kernel vhost backends as well as QEMU.

**Asterinas integration.** Prefer existing OSTD memory and I/O interfaces, including `IrqLine` for notifications and `DmaStream` for making kernelet buffers accessible to the host. Existing Asterinas network, socket, and block I/O stacks should support TypedIO frontends alongside VirtIO frontends, with minimal changes to their callers. Breaking API changes are a last resort.

## Proposed change

A frontend submits Rust values describing an operation; its backend performs the operation through Linux. vOSTD and the host framework validate access, retain buffers, and deliver results, leaving device behavior to the drivers.

Consider a frontend reading 4 KiB from a disk into an existing OSTD buffer. Both sides use the same `BlockProtocol` definition, which groups the device's configuration, request, and reply types through the `Protocol` trait. Those types implement `Message`, the contract that permits their values to cross the kernelet–host boundary. A read is expressed as a `BlockRequest::Read` value containing a sector and destination buffers.

The example uses the prepared staging range directly. The [BIO frontend](2026-12-18-typed-io-block.md#a-4-kib-read) also copies a successful read back into the caller’s original segments.

The frontend first finds an authorized disk with `discover::<BlockProtocol>()`. It examines each `Device` through `config()` and opens a bounded request `Queue` on the selected device.

> **Direct memory access (DMA).** A device can read or write memory independently of the CPU. OSTD exposes these bytes through `VmReader` and `VmWriter`. A `Slice<Arc<DmaStream>>` selects a byte range and shares ownership of its storage.

For the block read, the frontend supplies a destination range as a `Slice<Arc<DmaStream>>`. Submitting this value lets the framework retain the buffer independently and give the host write access for the read operation.

A queue supports multiple outstanding requests. Each carries a **request tag** identifying frontend state; the driver matches arriving completions to their callers. The example uses the frontend’s synchronous `wait_reply` helper.

*Proposed frontend example. The caller supplies queue `options`, a prepared, shared DMA `buffer` of at least 4 KiB, and a valid `sector`. `BlockFrontend::new` installs the interrupt/completion worker; `submit` records local state before submission, and `wait_reply` waits on that state.*

```rust
let devices = discover::<BlockProtocol>()?;
let device = select_device(&devices)?;
let queue = device.open_queue(options)?;
let frontend = BlockFrontend::new(queue)?;

let destination = Slice::new(Arc::clone(&buffer), 0..4096);
let mut buffers = BoundedVec::<_, MAX_SEGMENTS>::try_new()?;
buffers.try_push(destination).map_err(|_| ReadError::TooLarge)?;
let pending = frontend.submit(BlockRequest::Read { sector, buffers })?;
let reply = wait_reply(pending)?;
match reply.status {
    BlockStatus::Success => buffer.sync_from_device(0..4096)?,
    BlockStatus::IoError => return Err(ReadError::Io),
}
```

On successful submission the host creates a `HostRequest`, which retains the destination independently of frontend handles. The registered backend passes it to a Linux adapter. The adapter reports **completion** only after every host access ends, making the final result available to the frontend.

With notifications armed, completion requests a **virtual interrupt**, a software interrupt delivered to a kernelet virtual CPU (vCPU). vOSTD invokes the driver’s `IrqLine` callback with the interrupted privilege level, including kernel level for deferred delivery; the driver drains tagged results and chooses which callers to notify. The helper returns the protocol reply on framework success. Only a successful device status permits the caller to synchronize and use the bytes. Trusted records retain storage until host access ends even if a caller abandons the request or the kernelet dies.

Streams use **byte pipes**, shared storage carrying ordered bytes. A connection handshake delivers `Producer` and `Consumer` endpoints; each reserves a range, transfers bytes, and commits progress. Pipes reuse the same discovery, typed messages, resource checks, and interrupts as block I/O.

The block and stream paths separate driver policy from trusted transfer mechanisms:

*Layer organization. Established stream payload travels directly through pipe endpoints.*

<pre class="mermaid">
%%{init: {"htmlLabels": false, "flowchart": {"htmlLabels": false}}}%%
flowchart TB
    A["Application I/O"] --&gt; K["Safe Asterinas&lt;br/&gt;frontend drivers"]
    K --&gt; P["Device protocols:&lt;br/&gt;Rust requests and replies"]
    P --&gt; V["vOSTD: queues, DMA buffers,&lt;br/&gt;byte pipes, IRQ delivery"]
    V --&gt; H["Trusted host framework:&lt;br/&gt;ownership and lifecycle records"]
    H --&gt; B["Safe Linux&lt;br/&gt;device backends"]
    B --&gt; L["Trusted Linux wrappers&lt;br/&gt;and existing drivers"]
</pre>

The trusted components are vOSTD, the host framework and wrappers, the message-derivation machinery, the loader, and the underlying Linux kernel. Device policies remain in safe frontend and backend code. Safe Rust does not itself prove those policies correct or ensure that a device makes progress.

| Layer | Responsibility | Excluded responsibility |
|---|---|---|
| vOSTD | Validate DMA ranges, retain local storage, expose bounded access, dispatch IRQ callbacks | Ports, connection policy, block ordering policy |
| Kernel proper | Socket state, block frontend, completion dispatch and task wakeups | Direct host-memory access or Linux calls |
| Host framework | Validate resource access, retain storage, account for requests, handle teardown | Device-specific interpretation of data |
| Safe backend | Authorization and device protocol, Linux adapter selection | Unchecked pointer access, device-access lifetimes |

### Protocol and message types

The frontend and backend need to agree on operations without sharing heap ownership or assuming that objects owned by a kernelet instance remain valid after that instance terminates. `Protocol` groups a device's configuration, request, and reply types; each must implement `Message` so the framework can transfer it safely. Both sides know every shared protocol and generated transfer-view definition; private fields restrict construction and access, not knowledge of the type.

A *schema* describes a message’s fields, variants and size limits. Its digest lets two builds compare definitions. Matching definitions alone cannot authorize a request.

A type is **exchangeable** in TypedIO when the framework can transfer its value between a kernelet instance and the host, or between instances, without giving safe receiver code access to unretained memory or depending on the sending instance to run cleanup. The proposed unsafe trait `Message` expresses this contract. A trusted derive macro checks ordinary structs and enums recursively; the shared message-support crate supplies audited implementations for primitives, supported containers and resource handles using vOSTD hooks. Application and device code use the trait through safe APIs. Each resource’s audited hooks specify its permitted transfer directions.

*Proposed type contracts; generated transfer code and routine definitions are omitted.*

```rust
/// Marks a type whose generated or audited transfer satisfies the exchange contract.
///
/// # Safety
/// Implementations must satisfy the documented exchangeability requirements.
/// The schema must describe the transfer representation and resource hooks exactly.
pub unsafe trait Message: Sized + 'static {
    type Host: Send + 'static;
    const SCHEMA: SchemaDigest;

    /// Canonical type descriptor emitted by the same trusted generator.
    const DESCRIPTOR: &'static [u8];

    /// Generated or audited transfer operations with private entry points.
    const OPS: &'static TransferOps<Self>;
}

/// Groups a device's configuration, request, and reply types.
pub trait Protocol {
    type Config: Message;
    type Request: Message;
    type Reply: Message;
    const ID: ProtocolId;
}
```

#### Exchangeable message types

> **Rust layout.** [Copy](https://doc.rust-lang.org/std/marker/trait.Copy.html) permits duplication, including duplication of a pointer. [`#[repr(C)]`](https://doc.rust-lang.org/reference/type-layout.html) specifies a layout convention that can include padding. Neither keeps the pointed-to storage alive.

An acceptable message must satisfy all of these requirements:

| Property | Requirement |
|---|---|
| Recursive admissibility | Every field belongs to the supported set below, including fields of inactive enum variants and generic type arguments used as fields. No blanket implementation for `Copy` types is allowed. |
| Bounded transfer | The schema bounds metadata size and container lengths. Transfer cannot follow arbitrary object graphs or depend on unbounded allocation. |
| Independent lifetime | The receiver owns its local value. Any usable external resource has framework-managed retention; no sender-local reference, allocator, callback, or destructor is needed to use or retire it. |
| Stable, valid capture | Submission captures a valid typed value while its storage is live and protected from mutation. Ordinary message fields have no interior mutability; concurrent access to DMA payload is governed separately. |
| Compatible representation | Generated transfer code preserves field values and type invariants, handles padding safely, and agrees on layout wherever it copies a representation directly. A schema digest alone does not prove these properties. |

The framework initially supports these types and compositions:

| Type | Admission rule |
|---|---|
| Scalars | `()`, integers, floats, `bool`, and `char`; target-dependent widths such as `usize` are part of the compatibility check. |
| Structs, newtypes, enums, tuples, and arrays | Every field or element is exchangeable. User-defined types derive `Message` and have no custom `Drop`; a type need not implement `Copy`. |
| `Option<T>` and `Result<T, E>` | Their contained types are exchangeable. The generated transfer preserves the active variant. |
| Framework `BoundedVec<T, N>` | Elements are exchangeable and the schema fixes a maximum length. Only live elements transfer; a local allocation pointer never does. Ordinary `Vec`, `String`, `Box`, and arbitrary `Arc<T>` have no implementation; supported DMA owners are the explicit exception below. |
| Thin raw pointers, `*const T` and `*mut T` for sized `T` | Transfer only the opaque address. The pointee is neither traversed nor retained and need not be exchangeable. No host access authority follows from the address. |
| DMA resources | The initial hook captures a prepared `Slice<Arc<DmaStream<FromAndToDevice>>>` as a request-scoped host handle. They do not import DMA owners into another kernelet or into replies. Neither the DMA object’s representation nor its `Arc` pointer crosses the boundary. |
| Pipe endpoints: `Producer`, `Consumer` | Audited hooks move the producer or consumer role and retain its pipe storage. These types are neither `Copy` nor `Clone`; transfer is rejected while a reservation is outstanding. `ProducerReservation<'_>` and `ConsumerReservation<'_>` are local borrows and are not exchangeable. |

References, function pointers, trait objects, unions, `MaybeUninit`, and interior-mutable types have no implementation in this version. References and safe function pointers would let safe receiver code access data or execute code whose lifetime has not been established. Other unsupported types require a separate audited extension; wrapping them in a `Copy` or `#[repr(C)]` struct does not make them admissible.

The generated host companion represents opaque addresses as unsigned integers of the agreed width so that worker transfer requires no blanket unsafe Send implementation. Raw pointers are permitted as data because safe code cannot dereference them. Transfer preserves their addresses without promising that they remain valid for memory access, even if echoed back to the sender. Trusted host adapters obtain buffer access through retained DMA resources, never by trusting a raw-pointer field. This distinction follows Rust's separation between [carrying a pointer and using it to access memory](https://doc.rust-lang.org/std/ptr/index.html#safety).

*Proposed admission examples; `Message` is the trusted derive macro.*

```rust
#[repr(C)]
#[derive(Clone, Copy, Message)]
struct ReadRange { sector: u64, bytes: u64 } // Exchangeable; direct-copy candidate.

#[derive(Message)]
struct ReadRequest {
    range: ReadRange,
    destination: Slice<Arc<DmaStream>>, // Exchangeable through framework retention.
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Borrowed<'a> { bytes: &'a [u8] } // Cannot derive Message.
```

#### Transfer representation

Shared Rust types define message structure; generated transfer code handles representation differences between independently compiled components. The trusted macro derives `Message`, a schema descriptor, and transfer code from its types. Generated field bounds and compile-time assertions check nested types and concrete generic instantiations; the macro does not guess their properties from names. The macro and its support code belong to the TCB.

Exchangeability does not require field-by-field serialization on every call. A `Copy` value with a verified layout, no uninitialized padding, and no fields requiring resource-transfer hooks can use a direct metadata copy, including opaque raw-pointer fields with compatible representations. For example, `ReadRange` can use this path after layout checks. `#[repr(C)]` alone does not establish these conditions. Default-layout structs, tuples, and enums remain admissible through generated field transfer, without assuming their native representations match across builds.

Resource-bearing messages need additional work even when their scalar fields can be copied directly. A block read transfers its sector and buffer descriptors while trusted hooks retain the backing and create host-local access handles. Bounded lists transfer their elements into reserved receiver storage. These operations still cost CPU time; the design eliminates unnecessary representation conversion, not ownership accounting or metadata capture.

The kernelet–host boundary uses a small versioned service ABI carrying scalars and bounded transfer records. **Metadata**, the operation description and resource identifiers, is captured into host-owned storage before asynchronous dispatch; **payload**, the actual I/O bytes, stays in retained storage. Records contain initialized fields with padding omitted or initialized, and no sender-local owning objects. Raw-pointer fields travel as addresses; worker queues carry these records rather than granting arbitrary message types `Send`.

Build and loader checks must admit only trusted generated or audited implementations, including their transitive dependencies and macro expansions; a top-level `unsafe` lint alone does not establish the transfer invariants. Protocol definitions remain above vOSTD, so adding an operation requires no handwritten device-specific unsafe code.

Submission captures a valid typed value while it remains stable, preserving `bool`, `char`, and enum validity. Byte-oriented ingress must instead validate before constructing Rust values. Runtime checks still enforce sizes, device state, rights, and retention. Capture is synchronous and bounded; the host retains no caller argument address afterward.

### Device discovery and configuration

A frontend must find a device it is allowed to use and learn its limits before submitting I/O. `discover<P>` returns matching `Device<P>` handles; `config` exposes an attachment's configuration, and `open_queue` creates its request queue.

> **Capabilities.** A capability is an unforgeable handle granting specific access to a resource. A generation number distinguishes a reused handle slot from its previous occupant.

The **holder**, the host process that creates and controls a kernelet, attaches devices before start, assigning a device instance and restricting its resources, peers, and access rights. Discovery returns a snapshot of those attachments. Live reconfiguration uses removal followed by a new generation; removal rejects new submissions, signals the driver through its IRQ line, and lets existing accesses finish. Handles from an old generation cannot name the replacement.

TypedIO’s device handles and DMA objects serve as capabilities. vOSTD constructs them with private fields through discovery and OSTD-compatible DMA APIs; a bounded buffer range limits the bytes a request may access. When a request reaches Linux, the host checks the handle's owning kernelet, object generation, access rights, and permitted use with that device.

Discovery skips other protocol IDs. A matching ID with an incompatible framework ABI or schema fails enumeration with `Incompatible`. A breaking semantic change requires a fresh protocol ID even if the fields stay identical. Queue opening negotiates features. It requires exact agreement on the generated schemas of configuration, request, and reply types; their digests cover field types, variants, limits, target properties, and any directly copied layouts. The checked binding is retained in `Queue<P>`; submission obtains type information from `Message`, never from a caller-provided digest.

The boot service table must already match. The framework ABI here versions the TypedIO binding within that table.

Opening reserves queue storage and **completion credits**, one reply slot for each request the queue can accept. It runs in a **sleepable context**, where the calling task may block while waiting for memory or locks. A credit is reserved before accepting a request so a full reply queue cannot block cleanup.

See [discovery and queue options](../../typedio-api/vostd/device-and-queue.md) for the setup contract.

The block configuration supplies capacity, logical-block size (the required transfer unit), transfer limits, and read-only policy. Selecting a device does not bypass those limits: the host checks each submitted operation against the attachment.

### From a Rust value to an accepted request

Checking a buffer handle and retaining its storage must happen under the same registry lock. Otherwise another worker could recycle the slot between those steps. For a read into two destinations, the host checks and retains each one in turn. If the second has been withdrawn, the host must release the reference it just acquired on the first. Even a request whose scalar fields fit in registers needs a rollback path.

**Binding.** At registration, generate a descriptor for each direction from the same definition as the encoder and decoder. Walk fields in declaration order, assigning explicit variant numbers and recording integer widths, byte order, sequence bounds, resource kind, access direction and hook version. Include offsets, alignment, total size and target ABI for any direct-copy region. Reject recursion without a static bound, overflowing maximum sizes and unknown hooks. A digest selects a candidate. Compare the canonical descriptors during discovery and reject any mismatch before allocating a usable queue. Allocate a new protocol ID for semantic changes with identical layouts, such as a change of sector units.

**Opening a queue.** Bind an immutable role to the queue at open. The proposed [queue options](../../typedio-api/vostd/device-and-queue.md#roles-features-and-errors) select a general queue for Block, transmit or receive for vsock. The attachment limits the number of each role. Reserve one queue per role per attachment. Reject incompatible features and depth zero. Read the granted depth D from `Queue::depth` before sizing local tables. For depth D, compute the maximum request bytes, reply bytes and resource count from the bound schema. Reserve D slots with these capacities, D ready-list links and D dispatch links, using checked multiplication against both budgets. A fixed-size slot is expensive for a rare large variant. Measure bytes per idle queue before replacing slots with pools, since a shared pool must still guarantee retirement under pressure.

**Capture.** The proposed service takes the queue handle, tag, transfer-slot index and initialized length. Each index addresses a pre-registered staging area owned by the caller. vOSTD exclusively owns that slot until the synchronous call returns. The host bounds the index and length against the binding, copies once into private memory, and parses only that copy. Check every discriminant, element count, scalar validity and remaining length before constructing a value. Require exact consumption. A resource field carries a slot and generation. DMA slices also carry an offset and length as specified by the [message format](../../typedio-api/protocols/common.md#device-protocols). Check `offset <= size` and `length <= size - offset` before addition. Derive required rights from the operation and intersect them with the registration and attachment grants. A host write into a read destination requires write permission even if the descriptor claims read-only access.

| Phase | Trusted state and serialization | Failure or next owner |
|---|---|---|
| Prepare | vOSTD reserves the frontend tag and local owner references before entering the host. The host checks and reserves the tag and a free slot together under the queue lock. Preparing tags already exclude duplicates. | Duplicate tag, removal or pressure returns the complete input value. |
| Acquire | Under the resource registry lock, verify each live generation and acquire a lease in the same critical section. Record each acquisition in the slot. | Walk the initialized prefix backwards, release provisional charges and return the slot before vOSTD undoes local references. |
| Accept | Under the attachment admission lock then queue lock, recheck liveness, publish the slot, assign its sequence and link it for dispatch. The slot already owns every lease and its result credit. | Removal wins before this point or sees accepted work afterwards. Dispatch may race the service return. |
| Finish | A worker or cancellation path claims the terminal transition once under the queue lock. Close admission to new accesses and wait asynchronously for outstanding adapter references to reach zero. | The last release schedules retirement. A backend error follows the same path as success. |
| Retire | Publish the result and tag in the reserved slot. vOSTD acquires the record, adopts prevalidated grants and releases local pending references. | A live consumer pops once. Detachment discards unread results and closes unclaimed endpoints after excluding importers. |

Use a non-wrapping generation for each slot incarnation. A late cancellation checks both the queue generation and request identity. Reserve the frontend entry across the call with separate submitter and completion references. An inline completion can consume the BIO before the submitter returns. The returning thread may release its reference, but must never reinstall an ID into an entry that has already completed.

Prepare and acquire hold no admission lock across the boundary. A temporary attachment reference protects preparation against concurrent removal. The registry serializes grant withdrawal with lease acquisition. Withdrawal bars future acquisition while existing leases remain valid. Release provisional resources outside queue locks. The host never waits for a kernelet to drop a lock or run a destructor.

**Reply transfer.** Reserve frontend import records at open. Before claiming success, stage the complete reply and validate every recipient, generation, role and resource charge. Failure of a single finish claims `Framework(TransferFailed)` unless a stop already won. A failed pair returns both inputs without claiming success. Commit transfers the grants into the reserved result slots. Popping only adopts them, without further allocation or fallible authorization. A subsequent reset can make a granted endpoint terminal before pop. A discarded slot releases its grants exactly once.

At stable points every slot belongs to exactly one of free, preparing, active or ready. Their counts sum to D. An unconsumed reply still occupies its slot. Pop in publication order, including for posted receives whose matching order can differ from submission order. Thus D immediate completions followed by a stalled consumer can exhaust admission without preventing any of those D operations from finishing. Any transition from zero free slots to positive capacity latches a capacity event, including rollback of the final preparing slot. Otherwise a waiting producer could sleep forever on an empty queue. A local staging shortage follows the same [capacity and rearm rules](../../typedio-api/vostd/device-and-queue.md#submission-and-completion). A transient full queue returns the value in `WouldBlock(request)`. A permanent size or rights violation returns `Rejected(request, reason)`. Retrying a permanent error on a capacity interrupt would strand the caller.

### DMA buffers

An asynchronous request needs device-accessible storage that remains allocated until the device finishes. OSTD already provides the public buffer abstractions for this purpose. The first Block protocol uses bidirectional `DmaStream` staging buffers. The broader OSTD family below describes possible extensions. Only the staging buffers cross the boundary in this version.

> **Page lifetime.** [Pinning a page](https://docs.kernel.org/6.12/core-api/pin_user_pages.html) prevents reuse while an operation holds it. A [bounce buffer](https://docs.kernel.org/6.12/core-api/dma-api-howto.html) is temporary storage used when a device cannot safely access the original page. A read still needs a final copy into the destination.

The OSTD [coherent](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/mm/dma/dma_coherent.rs) and [streaming](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/mm/dma/dma_stream.rs) APIs own the mapping. A [slice](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/libs/aster-util/src/mem_obj_slice.rs) limits the byte range exposed through the [memory-access API](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/mm/io/mod.rs). Streaming mappings require explicit synchronization. The zeroing allocator requires CPU write access, so a `FromDevice` stream must use an existing segment or an uninitialized allocation.

For vOSTD, the device side of these DMA abstractions is the TypedIO host service. Allocation or mapping prepares storage for that service; submission authorizes a particular request to access a particular range. A disk read needs host write access, corresponding to `FromDevice`; a disk write needs host read access, corresponding to `ToDevice`. Bidirectional DMA buffers support either operation, while coherent buffers have no direction parameter. The framework checks the operation’s access requirements against the buffer’s allowed directions before accepting work.

**Transfer and request retention**

A request retains its local DMA owner and its **grant backing**, the host allocation from which the kernelet obtains its memory pages. The [lifetime section](#lifetime-and-resource-bounds) explains how these independent records survive early drop and instance death.

An Asterinas [block I/O request (BIO)](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/comps/block/src/bio.rs) owns its buffer segments until completion. The host needs its own reference in case the kernelet never runs that completion path.

Local vOSTD mappings first retain their untyped storage. TypedIO preparation registers only the ranges intended for host access and keeps the registration identity private. In the copied Block path only the staging pool needs this step. The `Message` support layer uses audited hooks to transfer that identity, range, and permitted access, retain the local owner, and construct a host-local buffer handle. Neither the guest’s `Arc` pointer nor its reference count or destructor crosses the boundary.

The initial DMA hooks grant request-scoped host access; they do not transfer DMA ownership between kernelets or import DMA owners in replies. Peer resource transfer supports host-owned pipe endpoints. Importing another instance’s DMA storage would need a separate lifetime and mapping contract.

Before dispatch, the host validates the owning instance, generation, range, direction, device authorization, and quota. The device address returned by `daddr()` is neither a host pointer nor sufficient authority. Rejection returns the original request and rolls back provisional retention.

This support is specific to the recognized DMA types, not a blanket implementation for `Arc<T>` or `Slice<T>`. The shared support crate defines `Message` so it can implement the trait for `aster-util`’s external `Slice` in the frontend build. It calls vOSTD’s resource hooks and keeps vOSTD independent of the kernel library. Backends receive host-local counterparts with bounded byte-access operations, not guest DMA objects.

#### Synchronization and host access

The baseline is Asterinas/OSTD [revision `ab9a4cfdc726263b3f41ccea0337633e24b443fc`](https://github.com/asterinas/asterinas/tree/ab9a4cfdc726263b3f41ccea0337633e24b443fc), vOSTD’s documented API reference. The local vOSTD DMA constructors currently return AccessDenied. The [DMA buffer contract](../../typedio-api/vostd/dma.md#allocation-and-mapping) describes the required implementation.

The initial vOSTD implementation uses coherent grant-backed storage: the CPU-visible and service-visible bytes are the same allocation. The existing vOSTD signatures take a segment for `map` or a frame count for `alloc_uninit`. The proposed [prepare_for_host](../../typedio-api/vostd/dma.md#allocation-and-mapping) registers staging storage before the driver shares its owner. Unsupported backing is rejected during preparation, allowing the frontend to copy into a supported DMA buffer. The caller’s `is_cache_coherent` argument cannot authorize an unsafe mapping: vOSTD must establish the actual access properties. DMA preparation requires interrupts enabled under the existing OSTD contract; drivers prepare buffers before entering the non-sleeping submission path.

Both streaming DMA synchronization methods are **non-sleeping** so drivers can call them in softirq context. The frontend calls `sync_to_device` after writing the buffer and before submitting it, and `sync_from_device` after a successful read completion and before accessing the data. Allocation, mapping, and host registration may sleep and belong in buffer preparation.

With the initial coherent storage, both calls check the direction and byte range without cache maintenance. The driver still calls them on every transfer. Only a future `DmaCoherent` type could omit them. The queue must still enforce publication ordering, and the caller must ensure that conflicting accesses through other aliases have ended.

OSTD can also maintain separate CPU-visible and device-visible storage. Supporting that configuration later must preserve its synchronization semantics: the host accesses the registered device-visible storage, and the stream’s sync methods transfer data as required. Selecting the CPU-visible storage merely because it is easier to access would bypass that contract. A separate Linux-side bounce buffer is the host adapter’s responsibility. Its read *copy-back* must finish copying data into the registered DMA range before completion.

> **Opaque copies.** An assembly routine copies bytes that may change concurrently without constructing ordinary Rust references to them. All other accesses must still be compatible with that copying method.

Reusing OSTD DMA types does not by itself make arbitrary Linux CPU accesses safe. TypedIO adds a trusted host byte-access adapter using bounded opaque copies compatible with vOSTD’s assembly-copy model. Safe host APIs expose copying operations, not slices into shared storage. Host parsers validate private snapshots of control data; mutable payload bytes never become unchecked addresses or allocation lengths. Cloned frames, userspace mappings, or pooled aliases may corrupt a faulty frontend’s I/O, but must not induce host Rust undefined behavior.

Direct hardware DMA is allowed only through an audited target whose entire data path preserves this access model; other targets use host-private bounce buffers. The Linux adapter performs any physical-device DMA mapping separately: vOSTD preparing a buffer for a TypedIO service does not prove that a particular Linux device can access it directly. Application memory initially enters through existing `VmReader`/`VmWriter` copying or owned untyped frames; neither an arbitrary userspace address nor a `Vec<u8>` becomes a DMA resource automatically.

### Request submission and completion

A device queue must handle many requests without making the frontend wait for them in submission order. `Queue::try_submit` accepts a request and a frontend-chosen `RequestTag`; `try_pop_completion` returns whichever completed operation is next available. A completion identifies its request and carries either the protocol reply or a framework error. Each accepted request reserves completion space, so publication never depends on the frontend consuming another result first.

The [queue API](../../typedio-api/vostd/device-and-queue.md#submission-and-completion) separates a frontend correlation tag from the framework request ID used for cancellation. A queue latches completion, capacity and removal events independently. Mark removal and claim all still-unclaimed requests under the attachment lock and its queue locks in queue ID order. Release locks before scheduling maintenance or notifications.

Event flags are latched: each remains set until `take_events` atomically returns and clears it, and repeated occurrences coalesce into one bit. Taking events neither removes completion records nor clears the attachment's permanent removed state. The [IRQ methods](#binding-a-queue-to-an-irq-line) use these flags to coordinate draining and notification delivery.

The frontend installs its tag-to-request entry **before** calling `try_submit`, because completion can arrive before submission returns. A tag must be unique among that queue’s accepted requests and unread completions; the framework rejects duplicates. The driver also keeps its local slot reserved until it has dispatched the completion. The returned `RequestId` supports cancellation; it need not be installed before matching a completion, because the frontend already knows the tag.

If requests A, B, and C finish in the order C, A, B, draining returns C, A, B and the driver completes each corresponding local request immediately. One interrupt can cover all three. The [service loop](#draining-and-re-enabling-notifications) dispatches results to individual callers or a batch without waiting on a particular request.

For a live frontend, each accepted request produces one result after the last host access, including requests that fail because of cancellation or device removal. If host access cannot be stopped, its resources remain retained and completion remains pending. Removal can notify the driver earlier, but cannot complete an active request prematurely. Rejection produces no completion and returns the unaccepted request. Trusted records retain the buffers independently of frontend handles.

**Cancellation and removal.** Under the queue lock, the first terminal claim wins among cancellation, removal, ordinary finish and paired publication. A claim closes admission to new accesses. Keep the slot until its dispatcher, handler or adapter relinquishes ownership and existing accesses drain. A parked receive has no device callback to wake it. Schedule [backend cleanup](../../typedio-api/framework/backend-api.md#dispatch-and-completion) for dispatched work on cancellation or removal, even with no traffic. Dropping the final queue handle closes admission and routes remaining work through removal with delivery disabled. For a live instance, transfer the slots to a preallocated vOSTD cleanup worker before disabling driver delivery. It polls outstanding retirements without busy-waiting, releases local DMA owners after retirement and discards unread replies through their resource hooks. Release the role after cleanup. For vsock, closing either queue also removes the attachment and shuts down its sibling. A mere loss of a request ID has no effect.

Submission copies bounded metadata and retains prepared DMA objects in preallocated slots. Resource-transfer failure rolls back provisional ownership before rejection. Queue capacity, retention slots, and completion records are reserved before acceptance; a full queue returns `WouldBlock`. DMA allocation or mapping, device opening, and large control-message preparation occur outside this path, with interrupts enabled and in a sleepable context as required.

**Ordering across workers.** A queue whose protocol requires ordered dispatch uses its preallocated dispatch links as an admission FIFO. At acceptance the framework appends one link under the queue lock before scheduling worker preparation. All admission checks and lease acquisition have already succeeded. Workers can finish preparation out of order. A single dispatcher removes ready heads under that lock, releases it and invokes the backend once per live head. A canceled head retires through the framework. A later ready link cannot pass an unfilled head. This gives the backend an ordered sequence of calls without exposing queue internals. Handlers may immediately hand work to asynchronous adapters, so completion order remains independent. Block and vsock TX require this policy. Posted RX receives can be matched as they become available.

### Backend framework

The **TypedIO host framework** delivers authorized requests, retains buffers, and returns asynchronous results. Safe backends implement device behavior using this framework and Linux adapters.

**Registration and dispatch**

The host registers a backend for an authorized device attachment before the kernelet starts. Registration binds trusted host validators for the operation, role, configured limits and resource directions to the handler. Run them on the private capture before acceptance. The router decides dynamic reachability after acceptance. Frontend discovery and queue opening refer to this same attachment. For each operation that survives pre-dispatch cancellation or removal, the framework calls the handler with a `HostRequest`, described below.

> **Linux workqueues.** A worker runs deferred work on behalf of a submitter. The worker keeps its own [CPU accounting group](../sharing-a-processor-politely.md), so its CPU time may be charged separately from the submitter’s.

Handlers run on bounded Linux work queues after the framework releases its service locks. This lets the *carrier*, the Linux task running a kernelet vCPU, return to kernelet execution; see [Tasks and virtual CPUs](../tasks-and-virtual-cpus.md). A handler may submit asynchronous Linux I/O, but must not wait for the frontend to make progress. Removal stops new dispatch while the framework retains the backend and adapter state needed by outstanding work.

**The backend request handle**

The framework constructs one `HostRequest<P>` per accepted operation. It owns the captured message, authenticated caller identity, retained resources, and reserved reply slot, independently of frontend request state.

A **host-local message** preserves the protocol’s variants and ordinary fields while replacing kernelet resource owners with bounded host handles. The generated companion `host::BlockRequest` replaces each DMA slice with a [HostBuffer](../../typedio-api/framework/backend-api.md#host-buffer-access) whose offsets start at the slice boundary. Each copy acquires an access guard under the queue lock, performs the bounded transfer outside it and releases the guard before returning. These views come from one shared protocol definition; no guest `Arc` or reference count transfers.

The [backend interface](../../typedio-api/framework/backend-api.md) binds the handle to the protocol P. Its message accessor borrows the generated host companion for P's request. Consuming finish methods accept only the corresponding host reply or a framework error. Dropping an unsubmitted handle requests error completion. A forgotten handle remains charged. Once an adapter owns the handle, successful cancellation fixes the result and the adapter alone releases its final access.

### Byte pipes and reservations

A stream needs to preserve byte order across calls and reuse storage as the reader consumes data. A byte pipe supplies `Producer` and `Consumer` endpoints for one direction; a connection uses two pipes. A safe backend requests their creation through the host framework, which reserves capacity and transfers the data endpoints in a connection event. The backend retains generic pipe-close authority, described below.

A pipe uses a circular buffer with host-owned, untyped, zero-initialized storage and trusted indexes. For capacity C, keep a read offset r and a published byte count u under the pipe lock. The next write starts at (r + u) modulo C. Use widened arithmetic. A producer may claim at most C − u bytes and a consumer at most u. Allow one claim per direction. Keep u unchanged during copies, so even a concurrent writer cannot overwrite a reader's active range. A producer commit adds its prefix to u. A consumer commit advances r modulo C and subtracts its prefix from u. The lock release after each copy and the next acquire order publication and reuse. On reset invalidate claims before discarding the count and keep their storage pinned until both accesses end. A stream **reservation** claims one contiguous range while bytes are transferred. The exact reservation used for messages can span the end of the ring.

Each pipe has its own metadata lock and readiness state, avoiding the experiment’s global wake queue. Shared IRQ lines can still schedule several sources’ service routines. Registry lookup and accounting remain bounded operations whose contention must be measured separately.

`ProducerReservation::produce` transfers bytes into that range; `ConsumerReservation::consume` transfers bytes out. Both use `commit` to finalize recorded progress: the producer publishes a prefix, and the consumer releases a prefix for reuse. The direct transfer helpers report partial faults so correct callers can commit only the transferred bytes.

`try_reserve` never sleeps or waits for space or data. Its `limit` is an upper bound: any nonempty contiguous range can satisfy the call, even if it is shorter than requested. A zero limit is invalid. A full producer or empty open consumer returns `WouldBlock`; an empty closed consumer reports end-of-file. Wraparound is handled with successive reservations.

Each reservation holds `&mut` access to its endpoint until it is committed or dropped. Endpoints are move-only, so safe code cannot create a second reservation or move an endpoint while that borrow is live. The frontend serializes concurrent application calls; vOSTD and the host still enforce reservation ownership at runtime, including when safe code forgets a reservation.

See the [pipe API](../../typedio-api/vostd/byte-pipe.md) for endpoint ownership, partial transfer and exact reservations.

*Proposed production through a connected, mutable `tx: Producer`. `reader` is a nonempty OSTD `VmReader`; `partial_result` separates the transferred count from an optional memory fault.*

```rust
let mut reservation = tx.try_reserve(reader.remain())?;
let (n, fault) = partial_result(reservation.produce(reader));
reservation.commit(n)?;
```

The caller reports `n` and any fault using its device API’s partial-I/O rules. After `commit` returns, the mutable borrow ends and `tx` can be used again. The consumer follows the same sequence with `try_reserve`, `consume`, and `commit`, handling `Ok(None)` as end-of-file. Nonblocking reservation does not imply that accessing application memory cannot fault; no pipe metadata lock is held during the payload transfer.

#### Vectored I/O

Asterinas socket callers supply `MultiRead` and `MultiWrite`, which operate on collections of application-memory ranges. Their [existing methods](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/src/util/iovec.rs) need a bounded OSTD writer or reader, rather than exposing one underlying buffer. The following reservation-scoped callbacks bridge those interfaces without a staging copy or a dependency from vOSTD on kernel-local traits.

The callback cannot retain its VM view beyond the reservation’s borrow. The framework measures cursor progress within the offered span, records that count for `commit` and rejects a different callback count. The direct helpers use the same accounting. A faulty callback can misreport progress and corrupt its stream, but cannot access beyond the reservation or expose uninitialized storage. Pipe storage is initialized before first exposure to a new pipe or protection scope; returned counts never grant memory authority.

*Proposed Asterinas adapter fragment. `source: &mut dyn MultiRead` is kernel-local; zero-length I/O returns before reservation. The adapter holds no socket-state spin lock during application-memory access.*

```rust
let mut reservation = tx.try_reserve(source.sum_lens())?;
let (n, fault) = partial_result(reservation.produce_with(|dst| source.read(dst)));
reservation.commit(n)?;
```

The receive adapter similarly uses `consume_with(|src| destination.write(src))`. It commits the reported prefix, or commits zero when peeking without consuming. A driver serializes use of each endpoint with a sleepable lock and releases it before waiting for pipe readiness.

#### Closing a pipe

Closing a connection needs authority that remains with its backend after the data endpoints move. Generic host pipe creation therefore also returns a host-local `PipeControl`, retained by the creator and not exchangeable. It identifies only that pipe and can be obtained only through checked creation; the safe Vsock backend owns the mapping from a flow to its pipe controls.

Close, reset, reserve, and commit are ordered under the pipe’s host lock. Closing production rejects new producer reservations and later producer commits. Closing consumption rejects reservations and commits on both roles. Reset rejects new producer and consumer reservations and their commits.

An already-running transfer may finish, but its reservation still retains storage and can be finalized for cleanup. Unpublished production is discarded, so a forgotten reservation cannot delay logical closure, although it can retain charged storage until access is known to have ended.

Dropping a reservation cancels uncommitted progress: a producer returns capacity, while a consumer leaves its data available. Both paths reevaluate readiness, including cancellation of a zero-byte prefix. Forgetting a reservation keeps it charged and prevents another reservation or endpoint transfer; explicit close/reset can still signal terminal state while retaining storage.

Dropping a live `Producer`, including one discarded with a completion, closes production and relinquishes its role; dropping a `Consumer` closes consumption and relinquishes its role. Successful transfer disarms the sender’s wrapper without closing the transferred role; rejection restores ownership.

Dropping `PipeControl` releases only that control handle and does not reset live endpoints. These handle drops are bounded and non-sleeping; deferred reclamation uses already reserved records and never releases storage beneath a reservation.

Forgotten handles remain charged. Instance death revokes its roles through host records after stopping carriers, without running `Drop`; active accesses still retain storage.

#### Notifications and readiness

Notifications should announce possible progress to an interested driver. Reserving bytes publishes neither data nor returned capacity and sends no readiness notification. This follows the [Kernelet Vsock notification experiment](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/book/src/design-proposals/2026-11-06-kernelet-vsock.md#profiling-and-the-reviewed-optimization): avoiding needless wakeups matters even when payload already uses shared storage.

**Readiness** means that an operation can proceed without waiting. `SPACE_AVAILABLE` means the producer can reserve its poll threshold, one byte by default. A blocked writer can request a separate `DEMAND_MET` threshold. `DATA_AVAILABLE` means the consumer can reserve published data. These predicates include reservation ownership, not just ring positions. Readiness is advisory: callers still handle `WouldBlock` and a prefix shorter than requested.

For level-triggered polling, register the local waiter before sampling
`Producer::readiness` or `Consumer::readiness` under the direction guard.
These snapshots leave pending events intact. A reserve-and-drop probe could
itself generate a fresh edge. After producer close, report readable data
until it drains, then report EOF. Never infer EOF from the close bit alone.

Every commit or cancellation checks both endpoints and latches an interested cause when readiness changes from false to true. This includes releasing an occupied role with a zero-byte commit or reservation drop, even though no byte counter changes. Closure and errors have separate terminal causes.

Applications can use `poll` or `epoll` to ask when a socket is ready even if no thread is blocked in a read or write. A frontend supplies an **interest mask** selecting the readiness causes it needs. It combines local blocking demand with independent poll/epoll subscriptions; the absence of a blocked read or write never proves that nobody is polling. vOSTD sees only the aggregate mask and an IRQ binding, not socket policy or task-wakeup registrations. An empty mask suppresses ordinary readiness delivery, while terminal causes remain pending for a bound driver.

Interest updates, reservation state changes, and rearming share the pipe's host lock. Enabling a previously disabled cause checks current readiness and latches it if already true; binding or updating interest also observes terminal state. Disabling a cause removes its obsolete readiness bit but preserves closure and errors. `rearm_irq` checks pending eligible causes, rather than repeatedly testing an already-ready level, so a continuously ready endpoint cannot cause an interrupt loop.

*Proposed initial Asterinas receive setup. Keep read interest enabled for sockets exposed to polling until subscriber lifetimes can be tracked reliably. The preallocated worker services pending causes and rearms; the producer uses `SPACE_AVAILABLE` in the same way.*

```rust
rx.set_interest(ConsumerInterest::DATA_AVAILABLE)?;
service.schedule();
```

A frontend with reliable subscription tracking updates the aggregate mask only when demand changes. It may select `empty()` only when neither blocking callers nor poll subscribers need ordinary readiness; every update schedules service before rearming.

A blocking frontend installs demand before its final readiness check. Its local wait primitive registers before retrying the entire reserve–transfer–commit operation, then sleeps only if progress remains impossible. The [Asterinas adapter](2026-12-18-typed-io-vsock.md#established-io) preserves signal-aware waits and balances each caller’s demand without removing other waiters or poll subscriptions.

Publication before interest installation is found by the installation check or retry; publication afterward leaves a pending cause. The worker updates local readiness and wakes waiters before rearming.

The endpoint lock serializes interest updates with local I/O and is released before sleeping. IRQ callbacks only schedule work; pending causes survive suppression and a reservation’s mutable borrow.

The [shared IRQ rules](#interrupt-delivery-and-completion-draining) still govern delivery and teardown. Terminal notification is never conditional on ordinary readiness interest. Removal racing registration or rearming must either be observed synchronously or leave a pending terminal cause; it cannot require another data commit. Instance death must publish its terminal state without waiting for a lock held by an evicted carrier, with retained host records supporting any deferred cleanup.

### Interrupt delivery and completion draining

An interrupt tells a driver that a device needs service; it need not identify a waiting task. TypedIO delivers queue and pipe notifications through a [vOSTD port of IrqLine](../../typedio-api/vostd/device-and-queue.md#interrupt-delivery). It preserves line ownership and callback timing. The port passes `PrivilegeLevel` because deferred dispatch from `handle_virq` has no trap frame. The frontend driver drains results or checks readiness, then chooses whether to run a completion callback, schedule work, or wake a task. Neither the host nor vOSTD maintains task-wakeup registrations for TypedIO requests.

> **Interrupt handlers.** An [OSTD interrupt callback](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/irq/mod.rs) runs with local interrupts disabled. This short, nonblocking phase is the *top half*. A driver usually schedules a worker to finish processing. The original [line handle](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/irq/top_half.rs) owns the callback registrations.

#### Binding a queue to an IRQ line

The frontend allocates a line, registers its callback, and binds the queue to that line. vOSTD translates the binding into an authorized host notification route containing the instance, resource generation, line identity, and target vCPU. The host sees no Rust callback address. Delivery enters vOSTD, which looks up the local line and invokes its callbacks.

Use a serialized worker for each source. Its service loop takes events, drains available results, handles state changes and retries until rearming succeeds.

*Proposed frontend setup. `service` is an existing driver worker with preallocated work state; `schedule` is safe in interrupt context, coalesces requests, and preserves a reschedule arriving while the worker runs.*

```rust
let mut irq = IrqLine::alloc()?;
let weak_service = Arc::downgrade(&service);
irq.on_active(move |_| {
    if let Some(service) = weak_service.upgrade() {
        service.schedule();
    }
});
queue.bind_irq(&irq)?;
service.schedule(); // Start draining explicitly; this queue cannot notify yet.
// Keep `irq`, `queue`, and `service` in the frontend until shutdown.
```

Binding leaves notification delivery disabled so the frontend can process existing work before enabling interrupts. Completions or removal events may already be pending; waiting for the first interrupt would leave them unprocessed. The worker drains and calls `rearm_irq`, enabling delivery only when no pending work remains.

The initial implementation uses a fixed target vCPU for each line. Several queues can share one line; its callbacks schedule the corresponding service routines, which inspect their own queues. A driver retains the original line handle carrying the registrations, not just a clone. Polling drivers may leave a queue unbound and use the same completion-draining API.

Queue and pipe bindings are bounded resources; the host accounts for bindings and retained notification state. A request completion does not get its own IRQ line.

The current prototype has virtual-interrupt pending bits and upcalls, but `vostd/src/irq/mod.rs` does not yet provide `IrqLine`; `vostd/src/vcpu.rs` treats `VIRQ_LINES` as a rescheduling signal. Implementing OSTD-compatible IRQ allocation and callbacks, source routing, and the publication/rearm handshake is proposed work. The framework must retain pending source identities independently of the coalesced vCPU bit and recheck them during dispatch, so acknowledgement cannot erase a concurrent notification.

#### Draining and re-enabling notifications

The host writes the result and publishes the ready flag with release ordering before signaling. A driver that reads the flag with acquire ordering sees the result even when polling without interrupts. When delivery is enabled, it also suppresses further notifications for that source, sets the virtual-interrupt pending bit, and wakes an idle carrier. Thus an IRQ is a coalesced prompt to inspect state, not one message per completion. Completion records remain queued until consumed, even if interrupts are masked.

A single serialized service routine drains each queue. Its interrupt callback may do a small bounded amount of work directly, or schedule a worker as above. The worker calls `rearm_irq` after draining; the local pending table selects the appropriate completion action for each tag.

Draining alone is insufficient because finding the queue empty and returning from the worker are separate steps. Suppose `try_pop_completion` returns `None`, then the host publishes a completion before the worker returns. Notifications are still suppressed, so that publication does not request an interrupt; returning without rearming could leave the completion unprocessed indefinitely.

`rearm_irq` closes this gap by checking the completion queue and pending causes under the same host lock used for publication. If work remains, it returns `false` and the worker drains again; otherwise it enables delivery before releasing the lock. Publication therefore either leaves work for another drain pass or requests a new interrupt after rearming. Merely clearing the vCPU’s interrupt bit never consumes a completion or a source’s cause bits.

`take_events`, completion draining, and rearming use bounded, non-sleeping service operations. A production worker limits work per pass; if its budget expires, it keeps notifications suppressed and schedules another pass before returning. It must not wait for another interrupt while work remains.

Completion consumption returns submission credits; capacity notifications prompt retry of `try_submit`, without promising that another producer has not already consumed those credits. Pipe readiness interest must not gate request retirement or completion recording on application waiters: asynchronous drivers still drain abandoned requests. A polling worker can suppress IRQ delivery while actively draining, then use the same rearm handshake before becoming idle.

#### Waiting belongs to the frontend

A synchronous driver wrapper can return a local `Pending<R>` handle, but that handle is ordinary frontend state. It contains a result slot and an OSTD `WaitQueue`; neither is registered with the host. Before submission the driver inserts the slot into its tag table. Its completion worker stores the result under the slot’s lock, releases the lock, then calls `wake_all`. It removes the table entry only after dispatching that result.

*Proposed frontend-only, uninterruptible helper. `Pending::try_take` takes the stored result under a lock; the initialized driver services the queue independently of this waiting task.*

```rust
fn wait_reply<R>(pending: Pending<R>) -> Result<R, RequestError> {
    pending.waiters.wait_until(|| pending.try_take())
}
```

OSTD’s [WaitQueue::wait_until](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/sync/wait.rs) registers a local waiter and rechecks the condition before sleeping, so completion between the initial check and sleep is not lost. No queue lock is held while waiting.

For a batch, the same completion worker updates a shared completed list or remaining-count and wakes a batch wait queue; the caller can wait for any result or all results without serializing device completion. Abandoning a local waiting handle does not prevent the worker from draining that request’s completion.

#### Removing devices and interrupt bindings

On removal, the framework preserves the removed state, records a notification cause, and rejects new operations while outstanding accesses finish. The driver keeps draining their final completions.

Unbinding disables host routing and invalidates its generation before line reuse; stale notifications cannot reach a replacement binding. Frontend shutdown unbinds the source, unregisters callbacks, and synchronizes with queued worker execution before dropping driver state. Callback removal must synchronize with dispatch and must not run from inside that callback.

Kernelet death detaches routing and stops carriers before abandoning local callbacks; host resource retirement requires no callback into the dead instance.

### Lifetime and resource bounds

Dropping frontend objects cannot be the cleanup protocol: a kernelet may forget them or stop executing entirely. Trusted vOSTD and host records therefore track accepted work independently. Drivers need no additional cleanup API to keep host accesses safe.

**Retaining and retiring requests**

Two retention records protect the same bytes. A trusted vOSTD pending reference retains the DMA owner, preventing local frame reuse or retyping; a host-owned **lease** keeps the containing grant backing alive independently of instance teardown. Both records must be established before host acceptance, independently of frontend handles. Host records contain page/range descriptions and host-owned state, never a pointer to a kernelet `Arc`, destructor, callback, or allocator.

**Retirement** records that backend access has ended. The live kernelet then *drains* those records: vOSTD processes them, releases its pending references, and makes replies available. **Detachment** disconnects a dead kernelet from host notifications and completion delivery.

<pre class="mermaid">
stateDiagram-v2
    [*] --&gt; Prepared: retain backing and reserve quota
    Prepared --&gt; Active: host accepts and retains allocation
    Prepared --&gt; Released: rejected or dropped before acceptance
    Active --&gt; Retired: all backend accesses end
    Retired --&gt; Released: live vOSTD processes final record
    Active --&gt; Detached: kernelet dies
    Retired --&gt; Detached: kernelet dies
    Detached --&gt; Released: no backend access remains
</pre>

After death, release also waits for carrier eviction and tenant mapping teardown.

For the overview's 4 KiB read, abandoning the frontend’s local pending handle leaves both retention records active at least until host access ends. Final completion waits for all CPU accesses, DMA, and any read copy-back. Only then may live vOSTD release its pending reference and expose the reply.

Internal retirement processing is independent of a caller waiting for its result. A live vOSTD can release its pending DMA reference after processing retirement; the bounded completion record remains until the driver consumes it or the instance is torn down. If the kernelet stops servicing retirement or completions, it exhausts its credits rather than gaining unlimited retained memory.

Death changes who performs reclamation. The host rejects new work, stops carriers using the existing eviction mechanism, detaches notifications, and destroys tenant mappings before releasing their allocations. The instance’s private state and heap can then be abandoned without invoking vOSTD or kernel-proper destructors. The grant allocation itself stays in a host-owned retired-allocation record until every host lease ends; no completion after detachment touches vOSTD's reference counts.

The current prototype frees each grant as a unit. Even one page still in use keeps the whole grant allocated. Charge its full extent once while any lease remains active.

Acceptance, removal, and teardown share a lock-protected decision about whether the instance can accept new work. Host ownership is recorded before work is dispatched, including work that completes immediately. Every failure before acceptance rolls back prepared references; after acceptance, exactly one final completion path owns retirement. Generation counters never wrap into reuse: exhaustion permanently disables the affected set of handle slots. Locks protect records, not payload copies, device calls, or waits.

Cancellation does not establish **quiescence**, the condition in which all current accesses have ended and no new access can begin. Unstarted work can terminate immediately; submitted Linux I/O retains its storage until completion or a backend-specific reset proves no future access. Safe backend APIs cannot release a retained DMA buffer early: borrowed host views cannot outlive their request, and asynchronous Linux wrappers consume the whole request into a framework-owned record of outstanding I/O. Completion publication waits for all such accesses, even if the backend asks to finish earlier.

#### Resource bounds

**Admission** accepts work only after reserving its resources. It charges DMA registration and retention slots, request and completion records, pipe capacity, the full retained allocations, and queued/running worker slots to the originating kernelet. Limits are reserved before acceptance; completions and teardown need no new allocation. Per-instance limits are backed by host-wide limits, so repeatedly killing and restarting kernelets cannot accumulate unbounded retired grants. Shared pipes are charged once to an explicitly designated attachment owner; a peer cannot evade its own request limits by sending work through them.

Worker limits bound each instance’s queued and concurrently executing handlers, backed by host-wide limits. Host-private adapter allocations and outstanding I/O records retain the originating attachment’s TypedIO accounting owner until retirement. These quotas do not enforce per-instance CPU time or Linux memory/I/O control-group limits on shared workers: worker execution does not inherit the carrier’s controller membership. Preserving that attribution requires explicit adapter support and is outside the initial guarantee.

A timeout can fail a peer operation or request cancellation, but cannot authorize freeing memory still accessible by a device. There is no unconditional wall-clock reclamation bound for arbitrary Linux I/O or faulting host user-copy operations. Backends with a bounded reset contract can provide one; otherwise the host **quarantines** the allocation, keeping it charged and unavailable for reuse. It refuses further admission as needed and reports the outstanding resource. This preserves memory safety while making the availability limitation explicit.

## Evaluation and evidence

### Alternatives and related work

The alternatives below are judged against the [design goals and requirements](#design-goals-and-requirements), especially safety, integration, trusted-code size, and efficiency.

| Alternative | Reason to defer or limit its use | When to revisit |
|---|---|---|
| Keep only existing per-device services | Avoids new framework work but duplicates isolation and lifecycle rules across devices | If only console output is needed |
| Transfer arbitrary native Rust objects | Couples heaps, layouts, destructors, and unload lifetimes; only checked exchangeable types are supported | Additional types with audited transfer contracts |
| Serialize every message field | Unnecessary for types with a verified direct-copy representation; retained for composites whose layouts differ | Measurements or deployment needs favor a uniform encoding |
| Require exclusive moves of new TypedIO buffers | Offers stronger no-mutation semantics but does not fit cloned/mapped OSTD and BIO storage | Workloads that need immutable snapshots or exclusive zero-copy objects |
| Use VirtIO as the native device interface | Preserves compatibility, but keeps the binary protocol separate from Rust type contracts and constrains device data paths; see [motivation](#what-virtio-already-provides) | Compatibility with existing VirtIO drivers and backends is the primary goal |
| Use shared metadata without locks immediately | Could reduce service calls, but requires proving safe index validation, publication, and withdrawal of access | Measurements show metadata operations dominate |
| Direct submission of caller BIO pages | The first port copies through staging and host-private pages to protect pool ownership and avoid unaudited aliases | After a per-allocation lease and target audit |

[RedLeaf (OSDI 2020)](https://www.usenix.org/conference/osdi20/presentation/narayanan-vikram), §3.1.1–3.1.5, is the closest ownership baseline. Its exchangeable set includes selected scalar types, recursive composites, tracked shared-heap references (`RRef<T>`), and supported trait interfaces mediated by proxies. TypedIO adopts recursive admission and tracked resource transfer, but retains existing DMA buffers and device handles rather than a general shared object heap or cross-domain trait calls. Unlike RedLeaf's pointer exclusion, TypedIO permits raw pointers as opaque addresses without memory access authority.

RedLeaf’s retry design relies on inputs remaining unchanged across failure. A [later analysis of Rust-system guarantees](https://sing.stanford.edu/site/assets/publications/tiffany-plos26.pdf), §3, shows how interior mutability can violate that assumption. TypedIO excludes interior-mutable metadata and makes no unchanged-input retry claim for its mutable payloads. RedLeaf already demonstrates zero-copy exchange between components isolated by language rules. TypedIO proposes adapting those principles to Linux-backed kernelets and existing OSTD storage.

[Theseus (OSDI 2020)](https://www.usenix.org/conference/osdi20/presentation/boos), §4.1–4.3, motivates preserving types and ownership across interfaces. Its shared runtime and forced stack unwinding, which runs cleanup for stopped tasks, differ from this book's destructor-abandoning teardown, so its reclamation argument cannot be imported.

[Tock (SOSP 2017)](https://tockos.org/assets/papers/tock-sosp2017.pdf), §4.2–4.4, informs per-client accounting and bounded access; its immediate grant reclamation relies on execution assumptions that concurrent Linux I/O does not satisfy.

[State spill (EuroSys 2017)](https://www.yecl.org/publications/boos2017eurosys.pdf), §§4 and 7, examines state that one component retains on behalf of another. It explains why moving policy out of a module does not remove outstanding callbacks and shared state. TypedIO deliberately retains a small lifecycle record in trusted host storage.

### Performance hypotheses and validation

TypedIO avoids device-emulation machinery on the kernelet side, but still pays for service entry, metadata copying, validation, locks, queueing, and wakeups. Reducing those costs is plausible; superiority over a tuned in-kernel VirtIO backend is not established. The [inter-component communication study (PLOS 2021)](https://mars-research.github.io/doc/2021-plos-ipc-overheads.pdf), §§2–3, also motivates measuring register, cache, and abstraction costs rather than counting privilege transitions alone.

#### Lessons from Kernelet Vsock

The [earlier experiment](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/book/src/design-proposals/2026-11-06-kernelet-vsock.md#profiling-and-the-reviewed-optimization) compared three notification policies, numbered **0, 1, and 2** in the implementation. The following medians come from 14 benchmark runs per case of serialized tenant echo, counting payload in both directions, with 64 KiB rings. They measure Kernelet Vsock, not TypedIO.

| Mode | Notification policy | 4 KiB (MiB/s) | 16 KiB (MiB/s) | 64 KiB (MiB/s) |
|---|---|---:|---:|---:|
| 0 | Reserve and commit notify the original shared wait queue | 257.3 | 644.9 | 1,510.4 |
| 1 | Suppress reserve notifications | 321.4 | 709.0 | 2,240.8 |
| 2 | Also separate poll delivery and gate blocking commit wakes on ring demand | 321.1 | 1,155.1 | 3,320.8 |

Mode 2 improved goodput over mode 0 by about 1.25×, 1.79×, and 2.20×. At 4 KiB it did not improve median goodput over mode 1, but the median of the per-run 95th-percentile (p95) round-trip latencies fell from 37.77 to 28.69 µs.

Mode 2 changes poll separation and demand gating together, so this comparison cannot isolate their individual contributions. Copies, service count, carrier parking, and memory protection were unchanged.

Separate 64 KiB diagnostic runs reduced unsuccessful retries from 20,608 to 1 while copied volume stayed constant. The counters count notification calls, not delivered interrupts; measured reserve/copy/commit intervals include preemption and are not a partition of CPU cost. The [retained evidence](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/book/src/design-proposals/2026-11-06-kernelet-vsock.md#validation-and-evidence), including the [benchmark summary](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/prototype/bench/vsock/comparison-summary.txt) and [profiling counters](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/prototype/bench/vsock/profile-summary.json), supports eliminating needless notifications before changing handles or memory protection.

These results motivate TypedIO’s [notification contract](#notifications-and-readiness) and [Vsock waiting policy](2026-12-18-typed-io-vsock.md#established-io). Per-pipe locking, subscriber tracking, and task-level IRQ delivery remain unmeasured extensions of that experiment.

These results establish a design priority, not an optimal configuration or a TypedIO speedup. The measured `vhost-vsock` reference was faster at 4 KiB, while optimized Kernelet Vsock won at 16 and 64 KiB. Its peer ran outside the VM on a different Linux version; the other peers ran inside. The direct-API diagnostic was only about 1–5% faster than the tenant peer at these sizes and changed both syscall entry and memory access, so it does not identify an isolated syscall cost. The experiment did not exercise TypedIO's proposed task-level IRQ path or establish multi-connection scalability.

#### Costs and validation

| Path | Potential benefit | Costs and fair baseline |
|---|---|---|
| Shared stream pipes | One payload store shared by endpoints; no forwarding copy | Two application-boundary copies, reservation calls, lock/cache traffic; compare matched virtio-vsock/vhost paths |
| Direct block DMA | Existing BIO storage reaches DMA without an added payload copy | Buffer-retention bookkeeping and Linux BIO work; VirtIO block can also avoid payload copies |
| Bounced block I/O | Safe compatibility with more targets | Extra copies may erase any transition savings |
| Host scheduling | No separate userspace backend process | In-kernel vhost already avoids that process; endpoint syscalls and worker scheduling remain |
| Batched requests/events | Fewer service calls and wakeups per operation | Latency tradeoffs, queue contention, and readiness bookkeeping |

TypedIO itself has not been executed. Its integration constraints come from source inspection; the preceding measurements concern Kernelet Vsock. The prototype baseline is repository revision `9cb55eccba6a0afe7ec162b286752ccc5ff267c8`, with Linux 6.12 and the Asterinas revision cited above. Existing frame, memory-access, BIO, and socket APIs establish integration constraints; none establishes the soundness or speed of the proposed wrappers.

Implementation validation must audit every unsafe wrapper against its access and lifetime contract, then test the [stated requirements](#design-goals-and-requirements):

| Area | Cases and acceptance criterion |
|---|---|
| Message transfer | Audit nested types, layout mismatches, padding, opaque pointers, dependency admission, stale device/DMA/IRQ generations, and resource-transfer rollback. No invalid Rust value or unauthorized access may be constructed. |
| Request lifetime | Exercise submit-versus-kill, inline/late completion, abandoned requests, early BIO drop, and partial copy-back. No access may reach reclaimed storage; each retired request has one final result and no callback enters a detached instance. |
| Queues and IRQs | Exercise out-of-order completion, shared lines, drain/rearm races, interest installation/removal versus publication or death, polling, and batch waits. Retained work must remain discoverable without a lost wake or unbounded interrupt loop. |
| Vsock and pipes | Exercise concurrent flows, incoming handshakes, delayed controls/address reuse, receive-credit exhaustion, partial/vectored transfers, full-to-available and reservation-release transitions, zero-byte cancellation, poll/epoll-only listeners, interrupted waits, peeking, endpoint drop/transfer, discarded completions, forgotten reservations, and shutdown races. Preserve ordering and partial-I/O behavior; no endpoint may access beyond retained storage. |
| Block integration | Run existing BIO/page-cache callers through pooled buffers, DMA direction/range checks, streaming synchronization, and flush barriers. Preserve completion ownership, writeback snapshots, and persistence ordering. |
| Resource bounds | Exercise saturation, quarantine, and repeated death/restart under per-instance and host-wide quotas. Charges remain until resources can be reclaimed, including whole grants retained by small requests. |

Performance comparisons must match backing devices, payload sizes, queue depths, core placement, polling, and batching across userspace and in-kernel VirtIO baselines. A minimal per-device native service with the same storage, scheduling, and copy policy isolates common-framework overhead. Compare direct metadata copying with generated field transfer where both apply; measure throughput, tail latency (delays among the slowest operations), CPU time, payload copies, service/notification counts, and retained memory.

Keep instrumented diagnostics separate from timing runs; count reservation/commit service calls, eligible and suppressed notifications, IRQ deliveries, worker activations, unsuccessful retries, and lock contention. Use benchmark-only controls to compare reserve-and-commit notifications, commit-only notifications, and independent poll/demand gating within TypedIO, holding storage, locking, and task scheduling fixed. Then isolate subscriber tracking, task-level waits, and batching.

Cover small-message echo, sustained streaming, multiple connections, and several runnable tasks per vCPU; sweep pipe capacity and verify notification savings do not merely move work into polling or worsen tail latency.

Include asynchronous backend CPU within a stated accounting scope without adding overlapping endpoint and VM totals. A win in one configuration does not establish a general ordering.

## Implementation and integration

Each proposed change has a test that can falsify its contract.

| Integration point | Change | Acceptance test |
|---|---|---|
| Shared protocol and host registration | Generate descriptors, local views and reversible resource hooks. Bind roles, limits and generations during open. | Change only the access direction on field two. Discovery must return `Incompatible` even if both Rust layouts are identical. |
| vOSTD queue and host dispatcher | Reserve fixed slots, admission links and terminal credits. | Fail each acquisition in turn, then submit D requests without draining. All D must retire and the next submission must return its input. |
| Host grant lifetime and teardown | Move grant freeing behind a host-owned reference count. Take a lease before dispatch. After carrier eviction and mapping destruction drop the sandbox reference. Schedule final freeing on the last release. | Kill the client between submission and read copy-back. No guest callback runs. The grant remains charged once until the last host access ends. |
| Virtual interrupt dispatch | Extend virtual line dispatch as described below. | Publish between the last empty pop and rearm, then just after successful rearm. Both schedules must drain without another submission. |
| Block frontend and Linux adapter | Stage before admission and sequence by placeholders. | Finish preparation in order W2, F, W1, fail a split after inline completion and cancel an unfilled slot. Observe one terminal status per accepted operation and no write crossing F. |
| Socket transport and host router | Add peer routing, paired delivery and generation checks. | Remove B immediately before and after pair commit. Count zero or two published results respectively. Reattach B and inject an old reset. The new socket must remain live. |
| Pipe endpoints | Add exact reservations and two independent space thresholds. | Start a six-byte record at offset 12 of a 16-byte ring. Fault on span two. Retry, truncate and read a second record. Check publication, byte counts and wakeups. |

**Dispatching virtual lines.** The current vOSTD handler groups `VIRQ_LINES` with the reschedule kick. Merely raising that bit cannot identify a callback. Add a bounded host bitmap per target vCPU with one slot per bound line and a generation per slot. On the first enabled cause, latch the source, suppress further kicks for it, mark its line under the route lock and retain a live carrier reference. Drop the lock before calling `klet_virq_raise`. A masked carrier retains pending work. Extend the handler to take pending line IDs and generations atomically in bounded batches. Reassert the bit if more remain and preserve existing reschedule behavior. Enter the local IRQ path for each matching binding. Shared lines schedule all registered service routines. Hold a dispatch reference across each callback and release the lookup lock before invocation.

Unbind invalidates the source generation under the source lock. Under the route lock remove only that source from the pending set. Clear the line bit only when no other source on that line remains pending. Otherwise keep the kick pending. Test by publishing on two queues sharing a line and unbinding the first before dispatch. The interrupt path drops the route lock before source access. Wait for in-flight dispatch from sleepable teardown context before recycling a callback slot. A worker that was already scheduled holds its own reference and checks generation before rearming. During instance death, detach delivery, wait for host route readers and carrier eviction and discard local callbacks. Waiting for a final guest acknowledgement would deadlock on a stopped carrier.

**Accounting check.** If two 4 KiB requests retain one 256 MiB grant, their incremental request charges are two slots and two lease records. The backing charge is 256 MiB once. On death transfer its accounting owner to the retired list without dropping the charge. With a 1 GiB retired-backing budget, four such distinct retained grants exhaust it. Reserve potential retirement against that budget on the first live lease, since death cannot wait for quota. Release it on the last lease. Count provisional pipe allocations before pair preparation and charge shared bytes once while counting flow records at both peers.

## Open questions

- How much host memory does reserving worst-case transfer slots consume at the required depth? Measure the idle footprint of the largest schema and compare separate size classes under the same completion guarantee.

- Can the trusted host perform the required concurrent byte accesses on each proposed target? Audit aliasing, cache maintenance and mapping lifetime before enabling direct access. Keep staging for targets that fail any check.

## Decision and follow-up

Pending review. The first milestone is a copied block read that survives forced client exit, followed by flush ordering and a two-kernelet stream exchange. Enable message sockets after the exact-reservation and threshold tests pass. Record the agreed guarantees and measured costs here before updating the ABI, interrupt and stopping chapters.
