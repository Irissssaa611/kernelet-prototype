# Queue API

## `Queue<P>`

```rust
/// A bounded request/completion queue for one device attachment.
/// Created by `Device::open_queue`; its protocol and attachment
/// generation are fixed.
pub struct Queue<P: Protocol> { /* private */ }
```

**Relationships.**
- Created by `Device::open_queue`.
- Used with `IrqLine` for interrupt-driven completion draining.

---

## `Queue::try_submit`

```rust
impl<P: Protocol> Queue<P> {
    /// Accepts an owned request and a frontend-chosen tag.
    ///
    /// Returns a `RequestId` on success.  Completion can arrive on
    /// another vCPU before this call returns — the caller MUST install
    /// the tag into its local pending table before calling `try_submit`.
    ///
    /// # Context
    /// Non-sleeping.  Does not allocate.  May run under a spin-lock.
    ///
    /// # Cancel safety
    /// An accepted request completes exactly once when host access ends.
    /// Dropping the `RequestId` does not cancel the request or release
    /// its buffers.
    pub fn try_submit(
        &self,
        request: P::Request,
        tag: RequestTag,
    ) -> Result<RequestId, SubmitError<P::Request>>;
}
```

**Input.**
- `request: P::Request` — an owned request value.  On rejection, returned
  intact in `SubmitError`.
- `tag: RequestTag` — a `u64` chosen by the frontend for correlation.
  Must be unique among this queue's in-flight requests (accepted but not
  yet consumed via `try_pop_completion`).

**Output.**
- `Ok(RequestId)`: the request was accepted.  vOSTD holds pending references
  to attached DMA buffers; the host framework has admitted the request.
- `Err(SubmitError)`: the request was not accepted.  All provisional DMA
  retention has been rolled back.

**Error conditions.**
- `SubmitError::WouldBlock`: no submission slot is available.
- `SubmitError::Rejected`: the host refused the request (invalid buffer,
  exhausted quota, removed attachment).
- `SubmitError::DuplicateTag`: the tag is already in use.

**Relationships.**
- `Queue::try_pop_completion` returns the `Completion` for this request.
- `Queue::cancel` accepts the returned `RequestId`.

---

## `Queue::try_pop_completion`

```rust
impl<P: Protocol> Queue<P> {
    /// Removes one available completion, regardless of submission order.
    ///
    /// Returns `None` when no completion is currently available.
    ///
    /// # Context
    /// Non-sleeping.  Does not allocate.
    pub fn try_pop_completion(&self) -> Option<Completion<P::Reply>>;
}
```

**Output.**
- `Some(Completion)`: a completed request.  The `tag` field matches the
  value passed to `try_submit` for that request.
- `None`: no completion is currently available.  The caller should either
  return to its event loop (if draining after an interrupt) or poll again
  later.

**Relationships.**
- Each accepted request produces exactly one `Completion`.
- `Completion::id` matches the `RequestId` from `try_submit`.
- `Completion::tag` matches the `RequestTag` from `try_submit`.

---

## `Queue::cancel`

```rust
impl<P: Protocol> Queue<P> {
    /// Requests cancellation of an in-flight request.
    ///
    /// Returns as soon as the cancellation is recorded.  Does not wait
    /// for host access to end and does not establish quiescence.
    /// The request will complete with `RequestError::Cancelled` after
    /// all host accesses have ended.
    ///
    /// # Context
    /// Non-sleeping.
    pub fn cancel(&self, id: RequestId) -> Result<(), CancelError>;
}
```

**Input.**
- `id: RequestId` — the value returned by `try_submit` for the request
  to cancel.

**Output.**
- `Ok(())`: cancellation was recorded.
- `Err(CancelError)`: the request ID is not recognized (already completed,
  never existed, or from a different queue generation).

**Relationships.**
- Cancellation does not release buffers — the completion is still published
  once all access ends.
- The frontend MUST still drain the completion to release its slot.

---

## `Queue::bind_irq`

```rust
impl<P: Protocol> Queue<P> {
    /// Binds this queue to a local IRQ line with notification delivery
    /// disabled.
    ///
    /// May allocate.  After binding, schedule the driver worker to drain
    /// completions and handle pending notification causes, then call
    /// `rearm_irq`.  This queue will not request an interrupt until
    /// rearming succeeds.
    ///
    /// # Context
    /// Sleepable.
    pub fn bind_irq(&self, line: &IrqLine) -> Result<(), BindError>;
}
```

**Input.**
- `line: &IrqLine` — must carry the callback registration that will handle
  this queue's interrupts.  Dropping that `IrqLine` handle removes its
  callbacks.

**Output.**
- `Ok(())`: the binding was created.  Delivery is suppressed; call
  `rearm_irq` after draining initial work.
- `Err(BindError)`: the line's generation is invalid or the queue is
  already bound.

**Relationships.**
- Creates a host-side notification route.
- `Queue::rearm_irq` enables delivery after draining.

---

## `Queue::unbind_irq`

```rust
impl<P: Protocol> Queue<P> {
    /// Invalidates the host notification route and its generation.
    /// After this call, stale notifications cannot reach this queue.
    ///
    /// The frontend MUST drain remaining completions before calling
    /// `unbind_irq`.  After unbinding, drop the `IrqLine` handle.
    ///
    /// # Context
    /// Sleepable.  Must not be called from inside the IRQ callback.
    pub fn unbind_irq(&self) -> Result<(), BindError>;
}
```

**Output.**
- `Ok(())`: the binding was removed.
- `Err(BindError::NotBound)`: this queue is not bound to an IRQ line.

**Relationships.**
- Call before dropping the `IrqLine` handle to ensure callback removal
  is synchronized with dispatch.

---

## `IrqLine`

```rust
/// An interrupt line for virtual interrupt delivery.
/// Defined by OSTD; TypedIO uses it for queue and pipe notification.
pub struct IrqLine { /* private */ }

impl IrqLine {
    /// Allocates a new interrupt line.
    ///
    /// # Context
    /// Sleepable.
    pub fn alloc() -> Result<Self, IrqError>;

    /// Registers a callback invoked when this line's interrupt fires.
    ///
    /// # Context
    /// The callback runs with local interrupts disabled (OSTD top-half
    /// context).  It MUST do only short, non-blocking work — typically
    /// scheduling a worker.
    pub fn on_active<F>(&mut self, callback: F)
    where
        F: Fn(&TrapFrame) + Send + Sync + 'static;
}
```

**Relationships.**
- Passed to `Queue::bind_irq` and `Producer::bind_irq` / `Consumer::bind_irq`.
- Dropping the `IrqLine` handle removes all registered callbacks.

## `Queue::take_events`

```rust
impl<P: Protocol> Queue<P> {
    /// Atomically takes and clears pending `QueueEvents` flags.
    /// Leaves completion records and the attachment's removed state
    /// unchanged.
    ///
    /// # Context
    /// Non-sleeping.
    pub fn take_events(&self) -> QueueEvents;
}
```

**Output.**
- `QueueEvents` bitmask of pending causes since the last `take_events`.
  See below.

**Relationships.**
- Used in the draining loop before `try_pop_completion` and before
  `rearm_irq`.

---

## `Queue::rearm_irq`

```rust
impl<P: Protocol> Queue<P> {
    /// Enables notifications only if no completions or unhandled causes
    /// remain.
    ///
    /// Returns `false`, leaving notifications suppressed, if more work
    /// needs service.  The check and enabling share the host lock used
    /// for publication — work published after a successful rearm will
    /// request a new interrupt.
    ///
    /// # Context
    /// Non-sleeping.
    pub fn rearm_irq(&self) -> bool;
}
```

**Output.**
- `true`: delivery was enabled with no work pending under the lock.
- `false`: work remains.  Run another drain pass.

---

## `RequestTag`

```rust
/// A frontend-chosen correlation value.  Carries no memory authority.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RequestTag(pub u64);
```

**Relationships.**
- Passed to `try_submit`.  Returned in `Completion::tag`.

---

## `RequestId`

```rust
/// An opaque framework identity containing the queue generation and
/// a non-reused request sequence number.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RequestId(/* private */);
```

**Relationships.**
- Returned by `try_submit`.  Used with `Queue::cancel`.

---

## `Completion<R>`

```rust
pub struct Completion<R> {
    /// The request's framework identity.  Matches the `RequestId` from
    /// `try_submit`.
    pub id: RequestId,

    /// The frontend-supplied tag, for correlating this completion to
    /// local state.
    pub tag: RequestTag,

    /// The protocol reply, or a framework-level error.
    pub result: Result<R, RequestError>,
}
```

**Relationships.**
- Returned by `try_pop_completion`.

---

## `SubmitError<R>`

```rust
pub enum SubmitError<R> {
    /// The queue is full.  Retry after `CAPACITY_AVAILABLE`.
    WouldBlock,

    /// The host refused the request.  The operation-specific cause
    /// is not recoverable for this request.
    Rejected(R, RejectionReason),

    /// The tag is already in use among in-flight requests on this queue.
    DuplicateTag,
}
```

On any error, the intact request `R` is returned (in `Rejected`), or the
caller still owns it (in `WouldBlock` and `DuplicateTag`).

---

## `RequestError`

```rust
pub enum RequestError {
    /// `Queue::cancel` was called and all host accesses have ended.
    Cancelled,

    /// The attachment was removed before the request could complete.
    Removed,

    /// The framework encountered an internal error.
    Framework(ErrorCode),
}
```

---

## `CancelError`

```rust
pub enum CancelError {
    /// The `RequestId` is not recognised (already completed, never
    /// existed, or from a different queue generation).
    InvalidId,
}
```

---

## `QueueEvents`

```rust
bitflags::bitflags! {
    pub struct QueueEvents: u8 {
        /// One or more completions were published.  Drain with
        /// `try_pop_completion`.  This flag is a hint, not a count.
        const COMPLETION_AVAILABLE = 1 << 0;

        /// A submission slot freed up.  Retry `try_submit`.
        const CAPACITY_AVAILABLE = 1 << 1;

        /// The attachment was removed and no longer accepts requests.
        /// Accepted requests still require final completion.
        const REMOVED = 1 << 2;
    }
}
```

---

## `BindError`

```rust
pub enum BindError {
    /// The IRQ line's generation is invalid.
    InvalidLine,
    /// This queue is already bound to an IRQ line.
    AlreadyBound,
    /// This queue is not bound to an IRQ line.
    NotBound,
}
```