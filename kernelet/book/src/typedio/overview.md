# Design Overview

Kernelets need block storage, vsocks, and other devices to run useful workloads.
Linux already provides the underlying devices.
The problem is the interface between a kernelet driver — the **frontend** — and the
Linux service that owns the hardware — the **backend**.
This interface must cover device discovery, configuration, data transfer, and
completion notification.

The current solution is VirtIO.
Asterinas has [working VirtIO drivers][virtio-drivers], and they serve production
workloads.
But VirtIO was designed for virtual machines separated by a hardware boundary.
Its binary descriptor protocol does not exploit what kernelets can do.
TypedIO is designed to fill that gap:
it adds a Rust-native path for device I/O that keeps typed contracts across the
kernelet–host boundary,
lets the framework retain resources independently of driver handles,
and exploits the shared kernel address space to reduce data movement.

[virtio-drivers]: https://github.com/asterinas/asterinas/tree/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/comps/virtio

## Where VirtIO falls short for kernelets

VirtIO standardizes virtual devices across operating systems.
It defines shared queues (*virtqueues*) carrying *descriptors*:
each descriptor specifies a buffer address, length, and access direction.
Feature negotiation selects optional behavior supported by both sides.
Backends can run in QEMU userspace, as in-kernel vhost drivers, or in a separate
userspace process through the vhost-user protocol.
Asterinas has [working VirtIO drivers][virtio-drivers], and they serve production
workloads.

Kernelets, however, offer a different starting point from a general-purpose VM:
safe Rust drivers, a trusted OS development framework, and a service interface to
Linux.
For this setting, adopting VirtIO as the native device interface has two drawbacks:

**VirtIO loses Rust's ownership and type contracts at the boundary.**
A VirtIO block request is a binary operation description plus buffer descriptors;
a descriptor's address and write flag do not express ownership of a Rust buffer.
Safe Rust wrappers can enforce such contracts within the kernelet,
but they must translate them into the separately specified binary protocol
and then reconstruct them on the backend side.

**VirtIO limits optimizations enabled by the kernelet architecture.**
Kernelets execute alongside the host and one another in a shared kernel address
space, with Rust's type and ownership rules constraining what safe code can access
at compile time.
This combination creates opportunities to share buffers directly,
eliminate intermediate copies, and process backend I/O in the host kernel without
a separate userspace process.
VirtIO's interfaces, designed for communication across VM boundaries,
limit how fully they can exploit these opportunities.

In short: VirtIO pays the cost of crossing a hardware-isolation boundary
that does not exist in the kernelet model.
TypedIO reclaims that cost.

## What TypedIO does differently

TypedIO replaces binary descriptors with typed Rust values and makes the framework
— not the drivers — responsible for retaining cross-boundary resources.
Three principles define the approach:

**Keep Rust types across the boundary.**
Requests and replies are Rust values implementing `Message` — no serialization,
no descriptor tables, no handwritten layout code.
The frontend submits a `BlockRequest::Read` containing a sector and destination
buffers.
The backend receives a typed host-local counterpart with bounded access to retained
storage.
Both sides share the same protocol definition;
the trusted framework handles transfer and representation.

**Let the framework own resources independently.**
DMA buffers, pipe endpoints, and other cross-boundary resources are retained by the
host framework through its own records.
These records are decoupled from frontend handles and backend completion:
a buggy frontend that forgets its pending request,
a terminated kernelet that never runs destructors,
or a backend that holds a hardware operation indefinitely —
none of these can leak host resources or give the host access to reclaimed memory.

**Reduce data movement.**
The shared kernel address space means DMA buffers need no extra copy between the
kernelet and the host.
Byte pipes share a single kernel buffer between two endpoints;
streaming data copies twice — once from the sender's application memory into the pipe,
once from the pipe to the receiver — without an intermediate host-kernel payload copy.
Backend I/O is processed in the host kernel rather than a separate userspace process.

Two things never happen:
the frontend never transfers ownership of its buffers to the host,
and the backend never holds a raw Rust reference to frontend memory.
The framework always stands between them,
holding independent retention records whose lifetimes are decoupled from both sides.

## Comparison with VirtIO

| Dimension | VirtIO | TypedIO |
|---|---|---|
| Request expression | Binary descriptors in virtqueues | Typed Rust values implementing `Message` |
| Type contracts | Binary descriptors; types encoded at submission and decoded at completion | Shared Rust protocol definition; type contracts checked at compile time |
| Resource ownership | Frontend retains buffers until completion; backend trusts descriptor flags | Framework records retain resources independently of both sides |
| Completion notification | Used-ring flag + device interrupt or eventfd | Virtual interrupt through OSTD `IrqLine`; frontend drains tagged completions |
| Backend location | QEMU userspace, kernel vhost, or vhost-user process | Linux kernel: safe backend + trusted framework + Linux wrappers |
| Data path | Indexed by guest-physical addresses; host translates before access; shared-memory extensions (ivshmem, virtiofs DAX) are additive | Shared kernel address space by construction; direct DMA access and shared pipe buffers without address translation |
| Trusted computing base | Entire VM boundary (QEMU + vhost + kernel device model) | Small additions to vOSTD + host framework + audited Linux wrappers |
| Device model | Fixed set in specification; new device types require spec amendments | Any device protocol defined in Rust; same submission/completion mechanisms reused |

Both are paths to connecting kernelets to devices:
VirtIO through the established binary protocol,
TypedIO through typed Rust messages.
Kernelet plans to support both.

## Design goals

Four goals drive the design.
They are stated here as the criteria against which every mechanism in the following
sections was judged.

**1. Device generality.**
Support block, network, vsock, filesystem, and other virtual devices without being
limited to VirtIO's device catalog.
Provide common mechanisms — discovery, configuration, data transfer, and
notification — that simplify both frontend and backend development.
Each *device protocol* defines its operations, message formats,
and execution rules in Rust, reusing the same queue, DMA, and interrupt primitives.

**2. Memory safety.**
Frontend and backend drivers are written entirely in safe Rust.
The trusted computing base — the code that must be correct for memory safety —
consists of:
small vOSTD extensions for resource transfer and IRQ delivery,
a host framework with bounded opaque-byte-copy adapters,
and audited Linux wrappers for block I/O and file descriptors.
This TCB must retain and safely reclaim cross-boundary resources
despite buggy, stalled, or terminated kernelets,
without relying on their destructors or cooperation.

**3. High performance.**
Exploit the shared kernel address space and Rust's safety guarantees
to reduce data movement and coordination costs:
process backend I/O in the host kernel,
eliminate intermediate payload copies between stream endpoints,
and avoid a second address-translation layer for DMA.
Measure against matched VirtIO configurations —
in-kernel vhost backends for block and network,
vhost-vsock for vsock streams,
and shared-memory paths such as virtiofs DAX —
not only against QEMU userspace baselines.

**4. Asterinas integration.**
Reuse existing OSTD memory and I/O interfaces wherever possible:
`IrqLine` for notification delivery,
`DmaStream` and `DmaCoherent` for making kernelet buffers accessible to the host,
`VmReader`/`VmWriter` for byte access,
`Slice<Arc<DmaStream>>` as the buffer handle already held by Asterinas BIOs.
Existing network, socket, and block stacks should support TypedIO frontends
alongside current VirtIO frontends with minimal changes to their callers.

## From goals to mechanisms

The rest of the TypedIO documentation shows how these goals translate into concrete
mechanisms.
Each section addresses a distinct part of the system:

- **[Architecture](architecture.md)** lays out the layers, their responsibilities, and
  the data flow from frontend submission to backend completion.
- **[Protocol](protocol/README.md)** defines how Rust types cross the boundary: the `Message`
  trait, admissible types, transfer representation, schema agreement, and device
  discovery.
- **[DMA and resources](dma-and-resources/README.md)** covers DMA buffer preparation, request
  retention, host access, synchronization, and the lifetime state machine that
  guarantees safe reclamation.
- **[Request pipeline](request-pipeline/README.md)** follows a request from `try_submit`
  through host admission, backend dispatch, completion publication, and IRQ-driven
  draining.
- **[Byte pipes](byte-pipes/README.md)** describes the circular-buffer storage, reservations,
  vectored I/O callbacks, readiness notification, and endpoint lifecycles for
  streaming data.
- **[Device designs](devices/README.md)** show how the common mechanisms are assembled into
  complete device protocols — starting with Vsock and Block — and how the safe
  backend integrates with Linux adapters.
- **[Interface specifications](interface-spec/README.md)** provide the exact Rust signatures,
  contracts, error conditions, concurrency rules, and inter-interface relationships
  needed by an implementer.

Start with [Architecture](architecture.md) for the big picture,
or jump into any section above for the mechanism you need.