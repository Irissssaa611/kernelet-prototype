# TypedIO

TypedIO is the standard interface for virtual devices in kernelets.

Kernelets need devices to run useful workloads: block storage for filesystems and vsocks for communication with host applications or other kernelets. Linux already provides the underlying devices and services. TypedIO exposes those resources as para-virtual devices: the kernelet submits operations to the host instead of driving physical hardware.

A standalone Asterinas kernel reaches its devices through VirtIO, but a kernelet build has no VirtIO transport. TypedIO takes its place. It defines a common interface between a kernelet driver, the **frontend**, and a Linux-side service, the **backend**, covering discovery, configuration, data transfer, and completion.

This part describes the implemented framework, TypedIO Block, and TypedIO Vsock, with their interfaces and design rationale together. Block registers disks such as `/dev/vda` in Asterinas. Vsock supplies `AF_VSOCK` stream sockets in kernelet builds and `/dev/klet-vsock` for host applications. The design began as the proposal [2026-11-08 TypedIO](../design/proposals/2026-11-08-typed-io.md); the [open questions](open-questions.md) identify remaining limitations. Existing-code excerpts name their source files. Only unimplemented extensions are labeled *Proposed*.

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
| [TypedIO Vsock](vsock.md) and [TypedIO Block](block.md) | The two implemented devices |
| [Future devices](future-devices.md) | Notes on a filesystem device and persistent memory |
| [Alternatives and related work](alternatives-and-related-work.md) | Designs considered and not taken |
| [Performance hypotheses and validation](performance-and-validation.md) | What the measurements established and what remains to validate |
| [Performance results](performance-results.md) | Measurements of the implemented devices |
| [Implementation status](implementation-status.md) and [Open questions](open-questions.md) | Implementation milestones and remaining questions |

## Why VirtIO is a poor fit

VirtIO standardizes virtual devices across operating systems. Native Asterinas already implements VirtIO frontends, so adapting a VirtIO transport to kernelets could reuse driver code. That transport is not present in the kernelet build.

<div class="background">

**VirtIO: queues and backends.** VirtIO uses binary device protocols and shared queues called *virtqueues*. A queue descriptor names a buffer address, length and access direction. A backend consumes those descriptors and performs the operation. Backends can run in a userspace device emulator or, for supported devices, in Linux’s vhost subsystem. Backend placement and protocol format are separate choices; a VirtIO operation does not necessarily require a userspace handoff.

</div>

Kernelets already have a [host-service interface](../design/the-kernelet-abi.md) and a trusted Rust framework. TypedIO uses that starting point in two ways. First, a shared Rust protocol definition generates fixed-layout transfers and resource hooks, so drivers use typed values while trusted code validates descriptors and reconstructs ownership. TypedIO still performs encoding, decoding and metadata copies; Rust types do not cross the ABI unchanged.

Second, the host calls a backend inline on the submitting carrier, the Linux task running a kernelet virtual CPU, instead of scheduling a worker for every request. Vsock additionally shares host-owned byte-pipe storage between endpoints, removing a backend forwarding copy from established streams. The implementation also combines a contiguous tenant-memory pipe copy with reservation and commit in one service call, requests a readiness notification only after an attempt that found a pipe not ready, or after partial progress on a socket that has been polled, and briefly polls before sleeping. These choices reduce service and wakeup costs; [Performance results](performance-results.md) reports the comparison with VirtIO Vsock on standalone Asterinas and on Linux.

[Byte pipes](byte-pipes.md#notifications-and-readiness) states the notification rules, and [TypedIO Vsock](vsock.md#data-path-and-waiting-policy) the waiting policy and its costs.

## Design goals and requirements

**Device generality.** Common discovery, configuration, transfer, and notification mechanisms support device-specific protocols without adopting VirtIO’s device types. Each **device protocol** defines its operations, message formats, and execution/completion rules in Rust. Block and Vsock are implemented; network and filesystem devices are not.

**Memory safety.** Frontends, protocols, and backend policy use safe Rust. The trusted computing base (TCB), the code relied on for memory safety, includes the TypedIO core halves, derive macro, `typed_io_hostlib` entry points and allocator, vOSTD, endovisor adapters, and Linux. Independent frame and page references retain buffers without relying on guest destructors. Fixed queue limits bound accepted work; they do not bound every frontend allocation or provide forced reclamation. The [shared-byte access audit](open-questions.md#cross-kernel-byte-access) remains incomplete.

**High performance.** Inline dispatch avoids a mandatory worker handoff for eligible requests. Linux file I/O uses retained page vectors; potentially blocking paths run on workers. Vsock shares host-owned pipe storage, with no backend forwarding copy. Notification and waiting policies follow measurements rather than assuming that fewer payload copies alone determine performance.

**Asterinas integration.** vOSTD supplies DMA storage over untyped grant frames and an OSTD-compatible `IrqLine`. The block frontend retains submitted block-I/O requests (BIOs) until completion. The `kernelet` feature selects TypedIO stream sockets, their syscall construction, and boot initialization. Native builds retain their VirtIO frontend selection.

**Non-goal: live reconfiguration.** The holder attaches all TypedIO devices before the first carrier starts. None is removed and none is added afterwards: each attachment lasts until the kernelet stops. Attaching, removing, or replacing a device of a running kernelet is not supported. It may be considered later; the [alternatives](alternatives-and-related-work.md) list what it would add.
