# Device Designs

The common mechanisms — queues, DMA buffers, byte pipes, and interrupts —
are assembled into complete device protocols by frontend and backend drivers.
This section describes two protocols in detail: Vsock for socket
communication and Block for storage.

Each device design covers the protocol types, the frontend integration
with Asterinas's existing stacks, the backend's use of the host framework,
and the data path from application I/O to Linux kernel submission.

Additional device protocols — filesystem, network, persistent memory —
are sketched briefly where the proposal addresses them, but the detailed
designs begin with Vsock and Block.

| You want to… | Read |
|---|---|
| Understand the vsock protocol: addressing, control delivery, connection setup, pipe assignment | [TypedIO Vsock](vsock.md) |
| Understand the block protocol: read/write/flush, sequencer ordering, Linux BIO submission | [TypedIO Block](block.md) |

The [interface specification](../interface-spec/README.md) gives the exact Rust
definitions for every protocol type, message variant, and configuration
field described here.