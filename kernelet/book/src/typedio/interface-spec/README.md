# Interface Specifications

This section defines every TypedIO interface with precise contracts:
signatures, input and output descriptions, error conditions, concurrency rules,
and relationships between interfaces.

Each specification answers the questions an implementer needs:

- **What does it do?** One sentence.
- **What goes in and out?** Each parameter and return value explained.
- **When does it fail?** Every error variant and its cause.
- **Where can it run?** Sleepable context, non-sleeping, interrupt context.
- **What must the caller guarantee?** Preconditions and ordering.
- **Which other interfaces does it interact with?** One-line relationships.

## Naming

Interface names must be unambiguous.
A name like `open` suggests opening a device; the method that opens a device's
request queue is `open_queue`.
Every name in these specifications has been checked against this standard.

## Conventions

- **RFC 2119 keywords** (MUST, MUST NOT, SHOULD, MAY) appear in uppercase for
  normative requirements.
- **`unsafe`** marks traits and functions whose safety contract is documented
  and must be upheld by the caller or implementer.
- **Sleepable context** means the function may block, allocate, or sleep.
  It must not run under a spin-lock or with interrupts disabled.
- **Non-sleeping context** means the function runs without sleeping or
  allocating. It may run under a spin-lock or with interrupts disabled.
- **Serialized** means at most one thread of execution may enter the function
  for a given object at a time; the caller is responsible for ensuring this.

## Document map

| Component | Spec file |
|---|---|
| `Message` trait, `Protocol` trait, `SchemaDigest` | [Message and protocol traits](message-and-protocol.md) |
| `discover`, `Device`, `open_queue`, discovery errors | [Device discovery](device-discovery.md) |
| `Queue`, submission, completion, cancellation, IRQ binding | [Queue API](queue-api.md) |
| `DmaCoherent`, `DmaStream`, `Slice`, synchronization | [DMA buffers](dma-buffers.md) |
| `Backend`, `HostRequest`, registration, `BlockTarget` | [Backend API](backend-api.md) |
| `Producer`, `Consumer`, reservations, `PipeControl` | [Byte pipes](byte-pipes.md) |
| `BlockProtocol`, `BlockRequest`, `BlockReply`, `BlockConfig` | [Block protocol](block-protocol.md) |
| `VsockProtocol`, vsock request/reply/event types, addressing | [Vsock protocol](vsock-protocol.md) |