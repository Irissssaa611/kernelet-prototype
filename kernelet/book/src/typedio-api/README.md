# TypedIO API Reference

These pages document the interfaces proposed in the [review draft](../design/proposals/2026-11-08-typed-io-review.md). See [TypedIO](../typedio/README.md) for the implemented interfaces. Start with the driver for your device.
Each driver page separates the kernelet frontend from the host backend and identifies
which existing kernel interfaces the implementation can reuse or must adapt.

| Layer | Reference | Responsibility |
|---|---|---|
| Shared protocols | [Common traits](protocols/common.md) · [Block](protocols/block.md) · [Vsock](protocols/vsock.md) | Define the configuration, requests, replies and transferable resources that both sides understand. |
| vOSTD | [Devices and queues](vostd/device-and-queue.md) · [DMA buffers](vostd/dma.md) · [Byte pipes](vostd/byte-pipe.md) | Let a frontend discover devices, submit work, drain completions and access data. |
| Host framework | [Backend API](framework/backend-api.md) | Authenticate callers, retain resources and publish results on behalf of backends. |
| Block driver | [Frontend](drivers/block.md#frontend) · [Backend](drivers/block.md#backend) | Translate kernel BIOs into requests and submit them to Linux in the required order. |
| Vsock driver | [Frontend](drivers/vsock.md#frontend) · [Backend](drivers/vsock.md#backend) | Connect sockets, route control messages and deliver both ends of a connection. |

For the design rationale, see [TypedIO](../design/proposals/2026-11-08-typed-io-review.md),
[Block](../design/proposals/2026-12-18-typed-io-block.md) and
[Vsock](../design/proposals/2026-12-18-typed-io-vsock.md).
