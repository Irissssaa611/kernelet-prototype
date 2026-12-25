# One request from end to end

A TypedIO frontend submits Rust values describing an operation; its backend performs the operation through Linux. Between the two, vOSTD and the TypedIO host framework validate access, retain buffers, and deliver results. Both are device-independent: the frontend and the backend alone define which operations a device offers and how each one is carried out.

The rest of this overview follows one request from the frontend to the backend and back: a block driver reads 4 KiB from a disk into a buffer that it already owns.

## The frontend submits a request

The driver’s code for this read is short.

*Proposed frontend example. The caller supplies queue `options`, a DMA `buffer` of at least 4 KiB held as an `Arc<DmaStream>`, and a valid `sector`. `discover`, `open_queue`, `KletBuf`, and the queue are framework APIs; `select_device`, `BlockFrontend`, and `wait_reply` belong to the block driver.*

```rust
// Step 1: find an attached disk and open a request queue on it.
let devices = discover::<BlockProtocol>()?;
let device = select_device(&devices)?;
let queue = device.open_queue(options)?;
let frontend = BlockFrontend::new(queue)?;

// Step 2: describe the read as a Rust value and submit it.
let destination = KletBuf::new(&buffer, 0..4096)?; // Lends 4 KiB of the DMA buffer.
let pending = frontend.submit(BlockRequest::Read {
    sector,
    buffers: [destination].try_into()?, // A bounded list of lent buffer ranges.
})?;

// Step 3: sleep until the backend's reply arrives.
let reply = wait_reply(pending)?;
```

**Step 1: discovery.** `BlockProtocol` is a type that the frontend and the backend share. The two are built separately, the frontend into the kernelet image and the backend into the host kernel, but both compile the same protocol definition. Through the `Protocol` trait, it names the block device’s configuration, request, and reply types. Each of those types implements `Message`, the contract that permits a value to cross the kernelet–host boundary. Drivers do not write that implementation by hand: a trusted derive macro generates it, together with the code that transfers the value.

`discover::<BlockProtocol>()` returns a `Device` handle for every disk that the host has attached to this kernelet. Each handle carries the disk’s configuration, a `BlockConfig` value holding properties such as its capacity and block size. The host sends this value to the kernelet during discovery, which is why the configuration type must be a `Message` too. The driver examines each configuration through `config()`, selects a device, and opens a bounded request `Queue` on it. `BlockFrontend::new` wraps the queue and installs the driver’s interrupt handling, which step 3 relies on.

<div class="background">

**OSTD: DMA buffers.** Direct memory access (DMA) lets a device access memory without a CPU payload copy. OSTD’s `DmaCoherent` and `DmaStream` own storage prepared for device access: coherent buffers need no explicit cache synchronization, while streaming buffers provide synchronization methods. Both expose byte access through `VmReader` and `VmWriter`. Asterinas’s `Slice<Arc<DmaStream>>` describes a bounded range while sharing ownership of the DMA object.

</div>

**Step 2: submission.** The read is a `BlockRequest::Read` value containing a sector and a list of destination buffers. A DMA object cannot itself travel in a request: it lives in the kernelet’s heap, and the host build does not even have its type. The driver therefore creates a `KletBuf`, or **kernelet buffer**: a TypedIO type that stands for the right to access one byte range of a kernelet’s DMA storage, here the right to write the first 4 KiB of the driver’s buffer. Submitting the request moves that right to the backend and copies no payload. From then on, the framework keeps the storage allocated until the backend returns the buffer, independently of the driver’s own handles.

A queue supports many outstanding requests, and they can complete in any order. `frontend.submit` therefore gives each request a **request tag**, records the tag in a driver-local table of pending requests, and passes the request and its tag to the queue. It returns a `pending` handle without waiting for the disk.

**Step 3: waiting.** `wait_reply` puts the calling task to sleep until the reply to its request arrives. The next two parts explain where that reply comes from and what wakes the task.

## The backend performs the request

On the host, a backend serves each attached disk. It is safe Rust code in the endovisor kernel module that implements the framework’s `Backend` trait, and host setup registers it for the disk before the kernelet starts. The simplified block backend below passes every request on to Linux.

*Proposed backend example, simplified. Host setup supplies `registry`, the authorized `attachment`, and a matching `target`. The [complete block backend](backend-framework.md#example-a-block-backend) adds a sequencer that orders each flush after earlier writes.*

```rust
struct BlockBackend {
    target: BlockTarget, // An authorized range of a Linux block device.
}

impl Backend<BlockProtocol> for BlockBackend {
    fn handle(&self, request: AcceptedRequest<BlockProtocol>) {
        // Separate the message, with its buffers, from the right to reply.
        let (message, completer) = request.into_parts();
        let reply = move |status| completer.finish(BlockReply { status });
        // Each call starts the Linux I/O and returns without waiting for it.
        // The target owns the buffers until the I/O has ended, then drops them.
        match message {
            BlockRequest::Read { sector, buffers } => self.target.read(sector, buffers, reply),
            BlockRequest::Write { sector, buffers } => self.target.write(sector, buffers, reply),
            BlockRequest::Flush => self.target.flush(reply),
        }
    }
}

// Host setup: serve the attached disk with this backend.
let registration = registry.attach::<BlockProtocol>(
    attachment,
    Arc::new(BlockBackend { target }),
)?;
```

When the frontend submits the read, the request names the disk and the buffer range through objects that the kernelet holds. Holding them is the authorization, so the host framework makes no permission decision. It finds its own record of the disk and checks that the buffer range lies in this kernelet’s memory. These steps can fail, but not for lack of permission: a quota may be exhausted, for example. It then creates an `AcceptedRequest` and calls `handle` on a Linux worker. The handler separates the request into its two parts: the message, which owns the buffers, and a `Completer`, which is the right to reply to this request.

The message inside is a `BlockRequest`, the same type that the frontend submitted, because both builds compile the same definition. The value itself did not cross the boundary: the two sides are built separately, and Rust fixes no layout that both would share. What crossed is a C-layout form of the request, derived by the macro, in which the sector is copied and each `KletBuf` is replaced by a descriptor of its range. The host framework rebuilt the request from that form. The backend thus receives the read as the typed value `BlockRequest::Read { sector, buffers }`, not as a binary descriptor that it must parse and validate.

The backend now owns the buffers. On the host, a `KletBuf` is an ordinary owned value, separate from the request that brought it: the backend can move it to wherever the I/O is performed, and can even keep it after it has replied. The storage stays allocated for as long as the backend holds the buffer, even if the frontend has dropped every handle of its own or the kernelet has stopped. The backend **returns** a buffer by dropping it. The drop frees nothing in the kernelet, because the backend runs in a Linux task and cannot reach the kernelet’s heap. It ends host access to the range and puts a *return record* in the queue that brought the buffer, where the reply will also go. The kernelet releases its own reference to the DMA object when the frontend next services that queue.

`BlockTarget` is a **Linux adapter**, a trusted wrapper that carries out an operation through an existing Linux interface, here block I/O. Its `read` method takes ownership of the buffers, starts the I/O, and returns; the handler never waits for the disk. When Linux has written the 4 KiB into the destination buffer, the adapter drops the buffer, which returns it, and then calls the closure, which finishes the request with a `BlockReply`. This is the request’s **completion**. Because the buffer was returned before the reply was queued, a frontend that sees the reply knows that host access to the buffer has ended. Finishing consumes the `Completer`, so a request cannot complete twice.

## The reply wakes the frontend

Completion is also what ends the wait in `wait_reply`. The host knows nothing about the sleeping task, so the wake-up happens inside the kernelet:

1. The host framework queues the reply, labeled with its request tag, on the frontend’s queue. It then raises a **virtual interrupt**, a software interrupt delivered to a kernelet virtual CPU (vCPU).
2. vOSTD handles the interrupt by invoking the callback that `BlockFrontend::new` registered on the queue’s interrupt line, an OSTD `IrqLine`. The callback schedules the driver’s completion worker.
3. The worker drains the completed replies from the queue. Draining also releases the kernelet’s references to the buffers that the backend has returned. For each reply, the worker uses the tag to find the entry in the driver’s table of pending requests, stores the reply there, and wakes the task sleeping in `wait_reply`.

`wait_reply` then returns the reply to its caller. After a successful read, the caller calls `buffer.sync_from_device(0..4096)` before reading the bytes. [Waiting belongs to the frontend](interrupts.md#waiting-belongs-to-the-frontend) shows the few lines that implement `wait_reply`.

Neither side has to behave well for this path to stay memory-safe. Trusted records in vOSTD and the host framework keep the storage allocated until the backend has returned the buffer, even if the caller abandons its `pending` handle or the kernelet dies.

## Architecture

The walk-through shows how TypedIO divides the work. Safe drivers on both sides decide device policy; the trusted layers beneath them transfer messages, retain buffers, and deliver interrupts.

*Layer organization. The frontend drivers and vOSTD are in the kernelet image; the host framework, the backends, and the wrappers are in the host kernel; both builds compile the device protocols. Byte pipes carry stream data for devices such as Vsock; see [Byte pipes and reservations](byte-pipes.md).*

```mermaid
%%{init: {"htmlLabels": false, "flowchart": {"htmlLabels": false}}}%%
flowchart TB
    A["Application I/O"] --> K["Safe Asterinas<br/>frontend drivers"]
    K --> P["Device protocols:<br/>Rust requests and replies"]
    P --> V["vOSTD: queues, DMA buffers,<br/>byte pipes, IRQ delivery"]
    V --> H["Trusted host framework:<br/>ownership and lifecycle records"]
    H --> B["Safe Linux<br/>device backends"]
    B --> L["Trusted Linux wrappers<br/>and existing drivers"]
```

The trusted components are vOSTD, the host framework and its Linux wrappers (including adapters such as `BlockTarget`), the `Message` derive macro with the transfer code it generates, the endovisor’s image loader, and the underlying Linux kernel. Device policies remain in safe frontend and backend code. Safe Rust does not itself prove those policies correct or ensure that a device makes progress.

| Layer | Responsibility | Excluded responsibility |
|---|---|---|
| vOSTD | Validate DMA ranges, retain local storage, expose bounded access, dispatch IRQ callbacks | Ports, connection policy, block ordering policy |
| Kernel proper | Socket state, block frontend, completion dispatch and task wakeups | Direct host-memory access or Linux calls |
| Host framework | Resolve resource handles to host records, retain storage, account for requests, handle teardown | Device-specific interpretation of data |
| Safe backend | Authorization and device protocol, Linux adapter selection | Unchecked pointer access, device-access lifetimes |
