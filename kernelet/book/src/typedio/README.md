# TypedIO

TypedIO is the standard interface for virtual devices in kernelets, serving the role that VirtIO plays in virtual machines. Kernelets can also use traditional VirtIO devices, but TypedIO aims to deliver better performance by exploiting the kernelet architecture.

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
| [Kernelet buffers](kernelet-buffers.md) | How a request lends payload storage to the host |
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

VirtIO is a natural candidate. It standardizes virtual devices across operating systems, and Asterinas already has [VirtIO drivers and queue support](https://github.com/asterinas/asterinas/tree/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/comps/virtio). Reusing them could reduce frontend work and preserve compatibility with existing backends.

<div class="background">

**VirtIO: queues and backend placement.** VirtIO defines binary device interfaces independently of the implementation language. Its shared queues, called *virtqueues*, contain *descriptors* specifying buffer addresses, lengths, and access directions. Feature negotiation selects optional behavior supported by both sides. See the [VirtIO 1.2 specification](https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html), especially §§1.4, 2, 3.3, and 5.

Backends process the requests. QEMU can consume virtqueues and issue host I/O in userspace. Linux also provides kernel backends for particular devices, including `vhost-net`, `vhost-vsock`, and `vhost-scsi`; these are not replacements for every QEMU device backend. See the [Linux 6.12 vhost drivers](https://github.com/torvalds/linux/blob/v6.12/drivers/vhost/Kconfig).

With kernel vhost, QEMU handles device and queue setup while a Linux backend processes ordinary I/O. This separates setup—the *control plane*—from routine processing—the *data plane*. Scheduling and notification costs remain. The [vhost interface](https://github.com/torvalds/linux/blob/v6.12/include/uapi/linux/vhost.h) exposes that setup to userspace.

*vhost-user* instead places the queue-processing backend in a separate userspace process. QEMU shares queue memory and notification handles with that process; ordinary I/O can bypass QEMU while still requiring userspace backend execution. See the [QEMU vhost-user documentation](https://www.qemu.org/docs/master/interop/vhost-user.html#introduction).

</div>

Kernelets offer a different starting point from a general-purpose VM: safe Rust drivers, a trusted OS development framework, and an existing [service interface to Linux](../design/the-kernelet-abi.md). For this setting, adopting VirtIO as the native interface has two drawbacks:

- **VirtIO loses Rust's ownership and type contracts at the boundary.** A VirtIO block request is a binary operation description plus buffer descriptors; a descriptor's address and write flag do not express ownership of a Rust buffer. Safe Rust wrappers can enforce such contracts, but they must translate them into the separately specified protocol and reconstruct them at the backend.
- **VirtIO limits optimizations enabled by the kernelet architecture.** Kernelets execute alongside the host and one another in a shared kernel address space, with Rust’s type and ownership rules constraining what safe code can access. This combination creates opportunities to reduce copying and coordination overhead. Virtual device interfaces should exploit these opportunities, but VirtIO’s existing interfaces, designed for communication across VM boundaries, limit how fully they can do so.

## Design goals and requirements

**Device generality.** Support a broad range of virtual devices, including block, network, vsock, and filesystem devices, without being limited to VirtIO’s device types. Provide common mechanisms for discovery, configuration, data transfer, and notification that simplify both frontend and backend development. Each **device protocol** defines its operations, message formats, and execution/completion rules in Rust.

**Memory safety.** Support frontend and backend drivers written entirely in safe Rust, with only small additions to the trusted computing base (TCB), the code relied on for memory safety: minimal vOSTD extensions and a small host framework with audited Linux wrappers. This trusted code must retain and safely reclaim cross-boundary resources despite buggy, stalled, or terminated kernelets, without relying on their destructors or cooperation. Bound and account for retained resources, and reclaim them only after all accesses have ended.

**High performance.** Exploit the shared kernel address space and Rust’s safety guarantees to reduce data movement and coordination costs. Process backend I/O directly in the host kernel to avoid privilege switching; eliminate stream forwarding copies by sharing a kernel buffer directly between the two endpoints of a Vsock. Explore direct host page-cache access (DAX) without adding a VM’s second address-translation layer, and avoid duplicate per-page metadata where host records can be reused.

**Asterinas integration.** Prefer existing OSTD memory and I/O interfaces, including `IrqLine` for notifications and `DmaStream` for making kernelet buffers accessible to the host. Existing Asterinas network, socket, and block I/O stacks should support TypedIO frontends alongside VirtIO frontends, with minimal changes to their callers. Breaking API changes are a last resort.

**Non-goal: live reconfiguration.** All the TypedIO devices of a kernelet are given when the kernelet is created. None is removed and none is added afterwards: each attachment lasts until the kernelet stops. Attaching, removing, or replacing a device of a running kernelet is not supported by the initial design. It may be considered later; the [alternatives](alternatives-and-related-work.md) list what it would add.
