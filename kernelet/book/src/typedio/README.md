# TypedIO

TypedIO is a proposed standard interface for virtual devices in Asterinas kernelets.
Asterinas currently uses VirtIO for device I/O; TypedIO is
being designed to complement it by exploiting the kernelet architecture for better
performance. 

TypedIO lets safe Rust frontend drivers submit typed Rust requests to Linux-side
backends, with the framework retaining resources independently and delivering
completions through virtual interrupts — without losing Rust's ownership and type
contracts at the boundary.

## Motivation

Kernelets need block storage, vsocks, and other devices to run useful workloads. Linux
already provides the underlying devices. The problem is the interface between a kernelet
driver (the **frontend**) and a Linux service (the **backend**).

The current solution is VirtIO. Asterinas has working [VirtIO drivers][virtio-drivers],
and they serve production workloads. But VirtIO was designed for virtual machines
separated by a hardware boundary; its binary descriptor protocol does not exploit what
kernelets can do:

- **VirtIO loses Rust ownership and type information.** A block request becomes buffer
  descriptors with addresses and flags, not a typed Rust value. The frontend encodes
  intent into binary descriptors; the backend decodes and reconstructs meaning from
  them. Safe wrappers can paper over this, but the protocol itself doesn't carry the
  contracts.
- **VirtIO limits kernelet-specific optimizations.** Kernelets execute in a shared
  kernel address space with Rust's safety guarantees enforced at compile time. This
  creates opportunities to reduce copies and coordination that VirtIO — designed for a
  VM boundary — cannot fully exploit.

TypedIO is designed to address these gaps. It does not replace VirtIO; it adds a
second, Rust-native path for device I/O that exploits the kernelet architecture:

[virtio-drivers]: https://github.com/asterinas/asterinas/tree/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/comps/virtio

- **Keep Rust types across the boundary.** Requests are Rust values implementing
  `Message` — no serialization, no descriptor tables, no manual layout.
- **Let the framework own resources.** DMA buffers, pipe endpoints, and other resources
  are retained by the host framework independently of the frontend's handles. A buggy
  or terminated kernelet cannot leak host resources.
- **Reduce data movement.** Shared address space means zero-copy DMA and direct pipe
  buffers between endpoints without intermediate copies.

See the [design overview](overview.md) for a comparison with VirtIO and the full set of
design goals.

## How it works

A frontend describes an operation as a Rust value — say, a `BlockRequest::Read` with a
sector and destination buffers — and submits it to a queue. vOSTD captures the value,
transfers metadata, and asks the host framework to retain any resources (DMA buffers,
pipe handles). The framework grants the backend typed access through `HostRequest`. After
the backend finishes and releases all accesses, the framework publishes a completion,
delivers a virtual interrupt, and the frontend drains the result.

The diagram below shows the layers and their responsibilities. For the detailed
architecture, see [Architecture](architecture.md).

```mermaid
%%{init: {"htmlLabels": false, "flowchart": {"htmlLabels": false}}}%%
flowchart TB
    A["Application I/O"] --> K["Safe Asterinas<br/>frontend drivers"]
    K --> P["Device protocols:<br/>Rust requests and replies"]
    P --> V["vOSTD: queues, DMA buffers,<br/>byte pipes, IRQ delivery"]
    V --> H["Trusted host framework:<br/>ownership and lifecycle records"]
    H --> L["Linux kernel<br/>backends and services"]
```

Two things never happen: the frontend never transfers ownership of its buffers to the
host, and the backend never holds a raw Rust reference to frontend memory. The framework
always stands between them, holding independent retention records whose lifetimes are
decoupled from both sides.

## Document map

The documentation is organized from concept to specification. Start at the level that
matches your need.

| You want to… | Read |
|---|---|
| Understand what TypedIO is and why it exists | You're here. Also [Overview](overview.md) |
| See the architecture and data flow | [Architecture](architecture.md) |
| Understand how messages cross the boundary | [Protocol](protocol/README.md) — start with the README |
| Learn how DMA buffers and resources are managed | [DMA and resources](dma-and-resources/README.md) |
| Follow a request from submission to completion | [Request pipeline](request-pipeline/README.md) |
| Understand byte pipes for streaming data | [Byte pipes](byte-pipes/README.md) |
| See the design of a specific device | [Device designs](devices/README.md) |
| Implement or review an interface | [Interface specifications](interface-spec/README.md) — exact signatures and contracts |

Each section's README is a map of that topic; follow the links to reach the detailed
design or the interface specification for a particular mechanism.

## What's next

[Overview](overview.md) explains the design motivation in depth: what problems VirtIO
has in a kernelet setting, what TypedIO does differently, and the concrete design goals
that follow from those choices.