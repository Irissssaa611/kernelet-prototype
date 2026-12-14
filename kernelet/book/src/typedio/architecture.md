# Architecture

TypedIO divides device I/O into five layers.
Each layer has a well-defined responsibility;
the trusted code that must be correct for memory safety is confined to specific
layers, while device policy lives in safe Rust above and below them.

## Layer model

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

**Application I/O** is the workload: a filesystem issuing block reads, a socket
sending data, a process calling `read()`.
The application does not know which transport carries its I/O.

**Safe Asterinas frontend drivers** implement device logic in safe Rust.
A block frontend converts Asterinas BIOs into `BlockRequest` values and dispatches
completions back to their callers.
A vsock frontend maintains port bindings, listeners, and socket state machines,
sending control messages and transferring stream data through byte pipes.
Frontends never call Linux directly and never hold raw pointers into host memory.

**Device protocols** are shared Rust definitions — the `Protocol` trait and its
`Request`/`Reply`/`Config` types — that both the frontend and backend compile.
A protocol specifies the operations a device supports, the shape of each message,
and the direction of any attached resources (DMA buffers, pipe endpoints).
Adding a new device protocol requires no new unsafe code:
the `Message` derive macro and the common transfer support in vOSTD
handle cross-boundary transport for every protocol,
so device authors write only safe Rust type definitions.

**vOSTD** provides the trusted primitives that carry protocol messages across the
boundary: bounded request queues, DMA buffer preparation, byte pipe storage, and
virtual interrupt delivery.
It validates DMA ranges, retains local storage references, and dispatches IRQ
callbacks, but does not interpret device operations or maintain socket tables.

**The trusted host framework** owns the records that make cross-boundary resources
safe to reclaim.
It validates resource access against per-instance capabilities,
retains grant-backed storage independently of frontend handles,
accounts for admitted requests against per-instance and host-wide quotas,
and handles teardown when a kernelet terminates.
The framework never interprets device-specific data —
it sees buffers and pipes, not sectors or port numbers.

**Safe Linux device backends** implement device behavior in safe Rust using the
framework's typed APIs.
A block backend receives `HostRequest<host::BlockRequest>`, validates the sector
range, and submits the operation through a trusted Linux adapter.
A vsock backend routes control messages between contexts and arranges byte pipes
for established flows.
Backends own authorization and protocol state but never touch unchecked pointers
or manage device-access lifetimes directly.

**Trusted Linux wrappers** are small, audited adapters that bridge the safe backend
to existing Linux kernel interfaces —
building `bio` structures and calling `submit_bio` for block I/O,
installing file descriptors and managing poll tables for sockets,
and performing bounded opaque byte copies into shared DMA storage.

## Responsibilities

The table below states what each layer owns and what it deliberately excludes.

| Layer | Responsibility | Excluded responsibility |
|---|---|---|
| vOSTD | Validate DMA ranges, retain local storage, expose bounded access, dispatch IRQ callbacks | Port allocation, connection policy, block ordering |
| Kernel proper (frontend drivers) | Socket state, block frontend, completion dispatch and task wakeups | Direct host-memory access or Linux kernel calls |
| Host framework | Validate resource access, retain storage, account for requests, handle teardown | Device-specific interpretation of data |
| Safe backend | Authorization and device protocol, Linux adapter selection | Unchecked pointer access, device-access lifetimes |

## Trust boundary

The trusted computing base for memory safety consists of:
vOSTD (queue management, DMA preparation, IRQ dispatch),
the host framework (resource retention, access validation, teardown),
the `Message` derive macro and its generated transfer code,
and the audited Linux wrappers.
Together they are the only code whose correctness is required to prevent
undefined behavior —
use-after-free of DMA storage, double-retirement of retained pages,
invalid Rust values constructed from cross-boundary data.

Everything else is safe Rust.
Frontend and backend drivers implement device policy —
block ordering, vsock connection state machines, flush barriers —
without `unsafe` and without the power to violate memory safety,
regardless of bugs.
Safe Rust does not prove these policies correct or guarantee that a device makes
progress; it guarantees that an incorrect policy cannot corrupt the framework or
leak host resources.

## Request life cycle

What follows traces a block read from submission to completion.
The same stages apply to every TypedIO device; later sections give the exact APIs
and contracts for each stage.

### 1. Preparation (frontend, sleepable)

The frontend obtains a DMA buffer through OSTD's `DmaStream::alloc` or
`DmaStream::map`, or reuses a buffer already held in an Asterinas BIO.
It constructs a typed request — `BlockRequest::Read { sector, buffers }` —
and records local bookkeeping (the BIO, a completion callback, a tag that
identifies this operation among the queue's outstanding work).
Preparation may allocate and may sleep; it runs outside the submission path.

### 2. Submission (frontend → vOSTD, non-sleeping)

The frontend calls `try_submit` on the queue opened for this device attachment.
vOSTD captures the request value — metadata is copied into a preallocated slot;
DMA buffers are retained through vOSTD-local pending references —
and forwards them to the host framework.
Submission does not sleep or allocate; a full queue returns immediately.
On rejection, vOSTD rolls back provisional retention and returns the intact
request.

### 3. Admission (host framework, synchronous)

The host framework validates the request against the calling instance's
capabilities: owning kernelet, attachment generation, buffer range, access
direction, device authorization, and per-instance quotas.
It then records a host-side **lease** on the grant backing the DMA storage —
independent of vOSTD's pending reference and independent of the frontend handle —
and constructs a `HostRequest` with bounded host-local buffer access handles.
If any check fails, the framework rejects the request and rolls back its records.

### 4. Dispatch (host framework → backend worker)

The framework inserts the admitted request into the attachment's worker queue
and releases its service locks.
The backend handler, running on a bounded Linux workqueue, receives the
`HostRequest` and can inspect the typed operation and caller identity.
It may complete the request synchronously (for errors or simple operations)
or pass it to an asynchronous adapter (for Linux block I/O).

### 5. Backend processing (safe backend + Linux wrappers)

The block backend's sequencer applies ordering policy —
for example, a `Flush` waits for all earlier writes to complete before submitting
the device flush.
When an operation is ready, the backend hands the `HostRequest` to a
`BlockTarget`, which consumes it.
The trusted Linux wrapper constructs one or more `bio` structures from the
retained DMA ranges, records ownership in an outstanding-I/O record,
and calls `submit_bio`.
The wrapper retains pages, the backing device, and module references until
the end-I/O callback fires.

### 6. Completion and retirement (Linux → host framework → vOSTD)

When all Linux I/O for a request ends —
every `bio` callback has fired, any bounce-buffer copy-back has finished,
and no host code retains access to the DMA range —
the wrapper retires the host lease.
The framework publishes a tagged `Completion` carrying the protocol reply,
removes the request from the outstanding set, and, if notifications are enabled,
sets the virtual interrupt pending bit for the queue's bound IRQ line.

### 7. Draining (vOSTD → frontend)

The virtual interrupt invokes the driver's IRQ callback.
The frontend's service worker drains every available completion through
`try_pop_completion`, matches each result to its local tag table entry,
calls `sync_from_device` on successful read buffers,
and delivers the final status to the waiting caller or BIO completion callback.
The worker rearms the IRQ line only when no work remains —
a handshake that prevents lost wakeups.

### 8. Teardown (any time after submission)

If the frontend drops its pending handle, forgets a tag, or the entire kernelet
terminates, the trusted records established at admission remain.
The host lease keeps DMA storage allocated until Linux access ends;
vOSTD-side references prevent frame reuse or retyping.
After all accesses end, the host retires its records.
For a live kernelet, vOSTD drains the retirement and releases the pending
references.
For a dead kernelet, the host detaches notifications, stops carriers, tears down
tenant mappings, and releases the grant allocation once every lease is retired —
without invoking a destructor in the dead instance.

No completion callback crosses the boundary after the instance is detached.

## Data path for streams

Byte pipes follow the same submission and completion stages for control messages
(setup, handshake, teardown), but once a connection is established, stream payload
takes a direct path:

```
Sender application memory
        │  copy
        ▼
   Pipe buffer (host-owned circular buffer)
        │  copy
        ▼
Receiver application memory
```

The pipe buffer lives in host kernel memory, accessible from both sides through
`Producer` and `Consumer` endpoints.
Reservations claim contiguous ranges; transfers move bytes in and out;
commits publish progress.
No control message, no queue submission, no metadata copy is needed per chunk
of stream payload — only the reservation and commit operations.

See [Byte pipes](byte-pipes/README.md) for the full mechanism and [Vsock design](devices/README.md)
for how pipes carry established connections.

## What's next

The following sections zoom into each mechanism.
Start with [Protocol](protocol/README.md) to understand how Rust types cross the boundary,
or jump to [Request pipeline](request-pipeline/README.md) for the exact queue, IRQ,
and completion contracts.