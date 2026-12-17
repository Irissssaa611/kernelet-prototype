# Lifecycle and Notifications

Byte pipes carry streaming data, but they also need to signal when a
connection ends, when a reader should wake up, and when a writer can
resume.
This document covers pipe closing, readiness notification, and endpoint
lifecycles — including what happens when a frontend drops an endpoint or
a kernelet dies mid-stream.

## Closing

Closing authority stays with the backend that created the pipe.
The host framework returns a `PipeControl` handle alongside the data
endpoints during pipe creation.
`PipeControl` is not exchangeable — it stays in the host, owned by the
safe backend that manages the connection.

```rust
impl PipeControl {
    pub fn close_producer(&self);
    pub fn close_consumer(&self);
    pub fn reset(&self);
}
```

| Method | Effect |
|---|---|
| `close_producer` | Rejects new producer reservations and later commits. Already-published bytes drain normally; the consumer sees end-of-file after they are exhausted. |
| `close_consumer` | Rejects new consumer reservations. The producer can still write, but no one will read. |
| `reset` | Rejects new reservations on both sides and discards all queued data. |

All three take effect under the pipe's host lock and return without waiting
for active transfers to finish.
An already-running transfer may complete; its reservation still retains
storage and can be committed for cleanup.
Uncommitted production is discarded — a forgotten reservation cannot delay
logical closure.

Dropping `PipeControl` releases only the control handle.
It does not reset the pipe or close the endpoints.
The host framework retains the pipe storage until both endpoints are
dropped or the owning instance dies.

## Readiness and notification

The pipe delivers an interrupt when a condition the frontend cares about
changes from false to true.
The frontend declares its interest; the framework latches causes and
suppresses delivery when no interested condition exists.

**Readiness predicates.**
- `SpaceAvailable`: the producer can reserve at least one byte.
- `DataAvailable`: the consumer can reserve published data (at least one
  byte, or end-of-file).
- `ProducerClosed`: the producer side has closed; the consumer will see
  end-of-file after draining remaining data.
- `ConsumerClosed`: the consumer side has closed; the producer's future
  writes will not be read.

Readiness includes reservation ownership, not just ring positions.
A full pipe with an outstanding `ProducerReservation` is not "space
available" even if the ring has room — the reservation blocks it.

**Interest masks.**
The frontend supplies a mask selecting which readiness causes it needs:

```rust
impl Producer {
    pub fn set_interest(&mut self, interest: ProducerInterest)
        -> Result<(), PipeError>;
    pub fn take_events(&mut self) -> ProducerEvents;
    pub fn rearm_irq(&mut self) -> bool;
}

impl Consumer {
    pub fn set_interest(&mut self, interest: ConsumerInterest)
        -> Result<(), PipeError>;
    pub fn take_events(&mut self) -> ConsumerEvents;
    pub fn rearm_irq(&mut self) -> bool;
}
```

`ProducerInterest` includes `SPACE_AVAILABLE`.
`ConsumerInterest` includes `DATA_AVAILABLE`.
Both support `empty()` — no ordinary readiness causes.

An empty interest mask suppresses ordinary readiness delivery but does
not suppress terminal causes (closure, errors).
A frontend with neither blocked callers nor poll subscribers can select
`empty()` to reduce interrupt load while still learning of closure.

**Interest and reservation ordering.**
Interest updates, reservation state changes, and rearming share the pipe's
host lock.
A commitment that makes space available while `SPACE_AVAILABLE` interest
is enabled latches the readiness cause.
A commitment that makes space available while interest is disabled does not;
enabling interest afterward checks current readiness and latches it if
already true.

The endpoint lock serializes interest updates with local I/O and is
released before sleeping.
The `rearm_irq` handshake for pipes works the same way as for request
queues:
- Checks pending eligible causes under the host lock.
- Returns `true` only when delivery has been enabled with no eligible cause
  pending.
- Returns `false` when work remains, so the service loop runs again.

## Notifications and the Vsock experiment

The design rule "reserving bytes does not notify" comes from a measured
result.
The [Kernelet Vsock experiment] compared three notification policies and
found that suppressing reserve-time notifications — only notifying on
commit — improved goodput at every payload size.
Mode 2, which additionally separated poll delivery from blocking wakeups
and gated commit notifications on pipe demand, improved 64 KiB goodput
by 2.2× over the baseline.

The experiment's lesson: the pipe should notify only when a transfer
changes a readiness condition a driver is actually waiting for,
not on every metadata operation.
TypedIO's interest-gated notification and reservation-excluded readiness
embody this lesson.

[Kernelet Vsock experiment]: https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/book/src/design-proposals/2026-11-06-kernelet-vsock.md

## Endpoint transfer and drop

Endpoints move between owners as connections are established.
A vsock `Established` event transfers a `Producer` and `Consumer` to the
frontend.
The transfer uses the same `Message` hooks as other resource types:
the sender disarms its wrapper, the receiver obtains the endpoint, and
no copy of the endpoint exists on both sides afterward.

Transfer is rejected while a reservation is outstanding —
the endpoint's `&mut` borrow prevents it.

**Dropping a live endpoint.**
Dropping a `Producer` closes production and relinquishes the producer role.
Dropping a `Consumer` closes consumption and relinquishes the consumer role.
A dropped endpoint included in a completion is treated the same way —
the transfer disarms the sender's wrapper without closing the transferred
role, but explicitly dropping the endpoint (through `Drop` or forgetting)
closes that direction.

Dropping an endpoint is bounded and non-sleeping.
The host records are updated under the pipe lock; deferred reclamation uses
already-reserved records.

**Death.**
If the kernelet dies while holding an endpoint, the host revokes the
instance's roles through its existing records after stopping carriers.
No `Drop` runs on the dead instance's endpoints.
Outstanding reservations retain storage until they are retired or the
host quarantines the allocation — the same lifetime rules as DMA buffers.

## What does not belong here

- How reservations work and how bytes are transferred:
  [Reservations and transfer](reservations-and-transfer.md).
- How the vsock backend creates pipes and delivers endpoints:
  [Device designs](../devices/README.md).
- Exact signatures, error variants, and the `PipeError` type definition:
  [Interface specifications](../interface-spec/README.md).