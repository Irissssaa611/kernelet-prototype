# Queue: Submission and Completion

A `Queue<P>` is the channel through which a frontend submits requests and
receives completions for a single device attachment.
It is created by `Device::open` and is bound to that attachment's protocol
and generation for its entire lifetime.

## The queue contract

Every queue obeys these invariants:

- **Non-sleeping submission.** `try_submit` never sleeps and never allocates.
  A full queue returns immediately.
- **Credit reservation.** Opening a queue reserves one completion slot per
  accepted request. An accepted request is guaranteed space for its reply.
- **Out-of-order completion.** Completions arrive in the order the backend
  finishes, not the order the frontend submitted.
- **Exactly one completion.** Every accepted request produces exactly one
  `Completion` when host access ends — including cancelled requests and
  requests on removed devices. Rejection produces no completion.
- **Independent retention.** Dropping the `Queue` handle or forgetting a
  request ID does not cancel accepted work or release its buffers.

## Submission

`try_submit` takes an owned request and a frontend-chosen tag:

```rust
impl<P: Protocol> Queue<P> {
    pub fn try_submit(
        &self,
        request: P::Request,
        tag: RequestTag,
    ) -> Result<RequestId, SubmitError<P::Request>>;
}
```

`RequestTag` is a `u64` value chosen by the frontend.
The framework uses it only for correlation — it does not grant memory
authority or resource access.
The tag must be unique among the queue's accepted-but-unconsumed requests;
the framework rejects duplicates.

`RequestId` is an opaque value containing the queue's generation and a
non-reused request sequence number.
It supports cancellation but is not required for matching completions —
the frontend uses its own tag for that.

**Installing the tag before submission.**
Completion can arrive on another vCPU before `try_submit` returns.
The frontend must insert the tag into its local pending table **before**
calling `try_submit`, so the completion handler can find the corresponding
caller state immediately:

```rust
let tag = self.pending.insert(bio)?;        // publish local state
match self.queue.try_submit(request, tag) {  // host can complete now
    Ok(id) => Ok(()),
    Err(e) => self.pending.reject(tag, e),   // roll back local state
}
```

If the frontend published the tag after submission, a fast completion could
arrive with a tag the frontend has not yet recorded — a lost wakeup.

**Submission path constraints.**
`try_submit` runs in a non-sleeping context.
DMA allocation, device opening, and other sleeping preparation must happen
before entering this path.

## Rejection

`SubmitError` carries the intact request on failure, distinguishing three
cases:

| Error | Meaning | Frontend action |
|---|---|---|
| `WouldBlock` | The queue is full; no submission slot is available | Retry later, typically after a `CAPACITY_AVAILABLE` event |
| `Rejected` | The host refused the request (invalid buffer, exhausted quota, removed attachment) | Drain the error; do not retry this request |
| `DuplicateTag` | The tag is already in use among in-flight requests | Choose a different tag |

On any rejection, the framework rolls back provisional DMA retention before
returning the error.
The frontend receives the intact request and its buffers remain valid.

## Completion

`try_pop_completion` returns whichever completion is next available,
regardless of submission order:

```rust
impl<P: Protocol> Queue<P> {
    pub fn try_pop_completion(&self) -> Option<Completion<P::Reply>>;
}

pub struct Completion<R> {
    pub id: RequestId,
    pub tag: RequestTag,
    pub result: Result<R, RequestError>,
}
```

A `Completion` identifies its request (`id`), carries the frontend's
correlation value (`tag`), and reports either the protocol reply or a
framework-level error.
Returns `None` when no completion is currently available —
draining is complete until the next interrupt or polling cycle.

| Result | Meaning |
|---|---|
| `Ok(reply)` | The backend finished the operation successfully; `reply` is the protocol's reply type |
| `Err(RequestError::Cancelled)` | The frontend requested cancellation and no host access remains |
| `Err(RequestError::Removed)` | The attachment was removed before completion |
| `Err(RequestError::Framework)` | The framework encountered an internal error |

Completions are consumed by draining — popping from the queue until it
is empty.
Records remain queued until consumed, even when interrupts are masked.

## Cancellation

`Queue::cancel(id)` requests that the backend stop work on a particular
operation.
It returns as soon as the cancellation is recorded;
it does not wait for host access to end.

Cancellation does not establish quiescence —
the condition in which no further access to a buffer can occur.
Submitted Linux I/O retains its storage until hardware completion or a
backend-specific reset.
Cancellation cannot authorize freeing memory that a device may still access.

After cancellation is recorded, the request will complete with
`RequestError::Cancelled` once all access ends.
The frontend must still drain this completion to release the request's
completion slot and local bookkeeping.

## Event flags

`Queue::take_events()` atomically returns and clears pending notification
causes as a `QueueEvents` bitmask:

```rust
bitflags::bitflags! {
    pub struct QueueEvents: u8 {
        const COMPLETION_AVAILABLE = 1 << 0;
        const CAPACITY_AVAILABLE  = 1 << 1;
        const REMOVED             = 1 << 2;
    }
}
```

| Flag | Meaning | Frontend action |
|---|---|---|
| `COMPLETION_AVAILABLE` | One or more completions were published since the last `take_events` | Drain with `try_pop_completion` |
| `CAPACITY_AVAILABLE` | A submission slot freed up | Retry `try_submit` (another submitter may have taken it) |
| `REMOVED` | The attachment was removed | Stop new submissions; drain remaining completions |

Flags are latched: each remains set until `take_events` clears it.
Repeated occurrences coalesce into one bit — two completions arriving
between `take_events` calls produce a single `COMPLETION_AVAILABLE` flag,
and the frontend drains both through `try_pop_completion`.

## What does not belong here

- How IRQs are bound to a queue and how the draining loop rearms delivery:
  [Interrupts and draining](irq-and-draining.md).
- How the backend receives and processes requests:
  [Backend dispatch](backend-dispatch.md).
- Exact signatures, error variants, and concurrency contracts:
  [Interface specifications](../interface-spec/README.md).