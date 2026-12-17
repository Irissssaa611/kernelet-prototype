# Byte Pipes

A block request or a vsock control message is a discrete operation:
submit, process, complete.
Streaming data — the payload of an established vsock connection,
the bytes flowing through a pipe between two endpoints — needs a different
primitive: a shared buffer that preserves order, reuses storage as the
reader consumes, and avoids a round-trip through the request queue for
every chunk of data.

Byte pipes provide this primitive.
A pipe is a circular buffer in host kernel memory with two endpoints —
a `Producer` and a `Consumer` — connected through host-owned storage and
trusted indexes.
No control message, no queue submission, no metadata copy is needed per
chunk: the endpoints transfer bytes directly.

## Pipe structure

```
    Producer endpoint                  Consumer endpoint
    (owned by sender)                  (owned by receiver)
          │                                   │
          │  try_reserve + produce + commit   │  try_reserve + consume + commit
          ▼                                   ▼
    ┌─────────────────────────────────────────────────┐
    │          Pipe buffer (host kernel memory)        │
    │  [ _ _ H E L L O _ _ _ _ _ _ _ _ _ _ _ _ _ _ ]  │
    │         ▲                         ▲              │
    │    published prefix        write position        │
    └─────────────────────────────────────────────────┘
```

The pipe buffer is zero-initialized, untyped storage.
The host framework owns the buffer and the trusted indexes.
The endpoints are the only way to read or write through it.

Each pipe is independent: it has its own metadata lock, its own readiness
state, and its own notification route.
There is no global wake queue shared across pipes.

## When pipes are used

Pipes carry established stream payload.
A vsock connection, once set up through control messages on a request queue,
receives two pipes — one for each direction.
The producer for the A→B pipe lives in endpoint A's frontend;
the consumer for that pipe lives in endpoint B's frontend.
Bytes written by A appear in B's consumer without passing through the
vsock backend.

Pipes can also connect a kernelet to a host application through a host-local
file adapter, or connect two kernelets directly.
In every case, the backend that creates the pipe retains a `PipeControl`
handle for closing and resetting it, while the data endpoints travel to
the communicating parties.

## Key properties

- **Ordered.** Bytes are consumed in the order they were produced and
  committed.
- **Bounded.** The pipe has a fixed capacity charged to an owning attachment.
- **Non-blocking reservation.** `try_reserve` never waits for space or data.
  It returns immediately with whatever contiguous range is available,
  which may be shorter than requested.
- **Framework-owned storage.** The buffer lives in host kernel memory.
  Dropping both endpoints does not leak the buffer; dropping a reservation
  cancels uncommitted progress.
- **Interest-gated notification.** The frontend declares which conditions
  it cares about (space available, data available).
  The framework delivers an interrupt only when an interested condition
  changes from false to true.

## Document map

| You want to… | Read |
|---|---|
| Understand endpoints, reservations, and how bytes are transferred | [Reservations and transfer](reservations-and-transfer.md) |
| Understand closing, readiness notification, and endpoint lifecycles | [Lifecycle and notifications](lifecycle-and-notifications.md) |

The [interface specification](../interface-spec/README.md) gives the exact signatures
and contracts for every type and method described here.