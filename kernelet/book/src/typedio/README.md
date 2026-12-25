# TypedIO

TypedIO is the proposed standard interface for virtual devices in kernelets. Native Asterinas supports VirtIO, but the current kernelet build has no VirtIO device transport. TypedIO connects that build to host services through typed protocols and retained resources.

Kernelets need devices to run useful workloads: block storage for filesystems and vsocks for communication with host applications or other kernelets. Linux already provides the underlying devices and services. The missing piece is a set of para-virtualized devices that are backed by Linux devices and services and exposed to kernelets.

TypedIO fills that gap. It defines a common interface to bridge a kernelet driver, the **frontend**, and a Linux-side service, the **backend**, covering discovery, configuration, data transfer, and completion.

This part describes the design of TypedIO. Unlike the component parts before it, it gives the design rationale together with the interfaces, because the two were developed as one. TypedIO is not implemented yet: code labeled *Proposed* shows intended interfaces, and the [implementation plan](implementation-plan.md) states the order of the work. The design began as the proposal [2026-11-08 TypedIO](../design/proposals/2026-11-08-typed-io.md).

The chapters are meant to be read in order:

| Chapter | Subject |
|---|---|
| This chapter | The problem, why VirtIO is a poor fit, and the design goals |
| [One request from end to end](one-request-from-end-to-end.md) | An overview that follows one block read from the frontend to the backend and back |
| [Where the backend lives](where-the-backend-lives.md) | Why a backend runs in the host kernel, and what separate builds cost |
| [Protocols and messages](protocols-and-messages.md) | The types that may cross the boundary, and how they cross |
| [Device discovery and configuration](discovery-and-configuration.md) | How a frontend finds its devices and opens a queue |
| [Kernelet buffers](kernelet-buffers.md) | How a request grants bounded host access to retained pages |
| [Request submission and completion](requests-and-completions.md) | The queue that carries requests and replies |
| [Backend framework](backend-framework.md) | The host API that a backend is written against, with two examples |
| [Byte pipes and reservations](byte-pipes.md) | Shared storage for ordered byte streams |
| [Interrupt delivery and completion draining](interrupts.md) | How a frontend learns that work is waiting |
| [Lifetime and resource bounds](lifetime-and-resource-bounds.md) | What stays allocated when a driver misbehaves or a kernelet dies |
| [TypedIO Vsock](vsock.md) and [TypedIO Block](block.md) | The two devices designed in detail |
| [Future devices](future-devices.md) | Notes on a filesystem device and persistent memory |
| [Alternatives and related work](alternatives-and-related-work.md) | Designs considered and not taken |
| [Performance hypotheses and validation](performance-and-validation.md) | What is measured so far and what must be tested |
| [Implementation plan](implementation-plan.md) and [Open questions](open-questions.md) | The work ahead and the questions not yet settled |

## Why VirtIO is a poor fit

VirtIO standardizes virtual devices across operating systems. Native Asterinas already implements VirtIO frontends, so adapting a VirtIO transport to kernelets could reuse driver code. That transport is not present in the kernelet build.

<div class="background">

**VirtIO: queues and backends.** VirtIO uses binary device protocols and shared queues called *virtqueues*. A queue descriptor names a buffer address, length and access direction. A backend consumes those descriptors and performs the operation. Backends can run in a userspace device emulator or, for supported devices, in Linux’s vhost subsystem. Backend placement and protocol format are separate choices; a VirtIO operation does not necessarily require a userspace handoff.

</div>

Kernelets already have a [host-service interface](../design/the-kernelet-abi.md) and a trusted Rust framework. TypedIO uses that starting point in two ways. First, a shared Rust protocol definition generates fixed-layout transfers and resource hooks, so drivers use typed values while trusted code validates descriptors and reconstructs ownership. TypedIO still performs encoding, decoding and metadata copies; Rust types do not cross the ABI unchanged.

Second, the host calls a backend inline on the submitting carrier, the Linux task running a kernelet virtual CPU, instead of scheduling a worker for every request. Vsock additionally shares host-owned byte-pipe storage between endpoints, removing a backend forwarding copy from established streams. These are concrete design differences; their benefit over a particular VirtIO frontend/backend pair remains to be measured.

## Design goals and requirements

**Device generality.** Support a broad range of virtual devices, including block, network, vsock, and filesystem devices, without being limited to VirtIO’s device types. Provide common mechanisms for discovery, configuration, data transfer, and notification that simplify both frontend and backend development. Each **device protocol** defines its operations, message formats, and execution/completion rules in Rust.

**Memory safety.** Support frontend and backend drivers written entirely in safe Rust, with additions confined to the trusted computing base (TCB), the code relied on for memory safety: the TypedIO image and host halves, vOSTD extensions and audited Linux wrappers. This trusted code must retain and safely reclaim cross-boundary resources despite buggy, stalled, or terminated kernelets, without relying on their destructors or cooperation. Bound and account for retained resources, and reclaim them only after all accesses have ended.

**High performance.** Submit directly through the carrier’s host-service path, use asynchronous Linux I/O, and avoid a mandatory worker handoff. Share byte-pipe storage for Vsock streams. Keep metadata and resource retention bounded, and measure service calls, copies and wakeups alongside throughput and latency.

**Asterinas integration.** Implement OSTD-compatible DMA storage and `IrqLine` in vOSTD. Register a TypedIO block frontend through the existing block-device interface while retaining submitted BIOs through completion. Add a separate TypedIO `AF_VSOCK` stream implementation under the `kernelet` feature, including socket construction and initialization: the current build excludes the VirtIO-dependent stream and transport modules, so registering a device alone cannot enable sockets. Native builds keep their existing frontend selection.

**Non-goal: live reconfiguration.** The holder attaches all TypedIO devices before the first carrier starts. None is removed and none is added afterwards: each attachment lasts until the kernelet stops. Attaching, removing, or replacing a device of a running kernelet is not supported by the initial design. It may be considered later; the [alternatives](alternatives-and-related-work.md) list what it would add.
