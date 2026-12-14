# DMA and Resources

A block read, a vsock stream, or any device operation that moves data needs
memory the host can access — memory that must stay allocated until the device
finishes, even if the frontend forgets about the request or the kernelet
terminates.

This section covers how DMA buffers are prepared, retained, accessed by the
host, and eventually released — and what bounds keep any one kernelet from
consuming unbounded host resources.

Two principles define the approach:

**Retention is decoupled from handles.**
When a request is accepted, the host framework records an independent lease
on the grant backing each DMA buffer.
This lease survives the frontend dropping its handles, forgetting tags,
or the kernelet instance dying without running destructors.
The buffer is freed only after every host access has ended.

**The host never sees a Rust slice into kernelet memory.**
Host backends access retained DMA storage through bounded opaque-byte-copy
operations.
No ordinary Rust reference crosses the boundary —
the framework stands between frontend memory and backend code.

## Document map

| You want to… | Read |
|---|---|
| Understand DMA buffer types, allocation, and synchronization | [DMA buffers](dma-buffers.md) |
| Understand how resources are retained, released, and accounted for | [Lifetime and resource bounds](lifetime-and-bounds.md) |

The [interface specification](../interface-spec/README.md) gives the exact signatures
and contracts for every DMA type, retention hook, and bound described here.