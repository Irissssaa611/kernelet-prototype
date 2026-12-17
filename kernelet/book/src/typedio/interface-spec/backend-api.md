# Backend API

## `Backend<P>` trait

```rust
/// Host-local views generated from the protocol's shared message types.
pub type HostRequestOf<P> = <<P as Protocol>::Request as Message>::Host;
pub type HostReplyOf<P> = <<P as Protocol>::Reply as Message>::Host;

/// Handles accepted operations for a registered device.
/// One implementation per device attachment.
pub trait Backend<P: Protocol>: Send + Sync {
    /// Called once per accepted request on a host worker thread.
    ///
    /// The handler receives an owned `HostRequest<P>` and may:
    /// - Complete it synchronously by calling `finish` or `finish_error`
    ///   within `handle`.
    /// - Pass it to an asynchronous adapter and return without completing.
    /// - Queue it for later processing by a sequencer or router.
    ///
    /// # Context
    /// Runs on a bounded Linux workqueue.  The framework has released
    /// all service locks before calling `handle`, so the handler may
    /// submit further work without blocking the admission path.
    ///
    /// The handler MUST NOT wait for the frontend to make progress
    /// (no blocking on frontend-side locks, no sleeping for frontend
    /// actions).  The kernelet may have died.
    fn handle(&self, request: HostRequest<P>);
}
```

**Input.**
- `request: HostRequest<P>` — owns the accepted operation and the right
  to produce exactly one completion.

**Relationships.**
- Registered per-attachment before the kernelet starts.
- `HostRequest::finish` and `finish_error` consume one request. A successful
  `HostRequest::try_finish_pair` consumes both requests.

---

## `HostRequest<P>`

```rust
/// Owns an accepted operation and its right to complete.
/// Cannot be cloned and cannot be completed twice.
pub struct HostRequest<P: Protocol> { /* private */ }

impl<P: Protocol> HostRequest<P> {
    /// Returns the authenticated identity of the submitting kernelet
    /// instance and attachment.
    pub fn caller(&self) -> Caller;

    /// Borrows the captured message and its bounded host resource
    /// handles.
    pub fn message(&self) -> &HostRequestOf<P>;

    /// Publishes a successful result carrying the protocol reply.
    /// Consumes this `HostRequest`.
    ///
    /// If the request was passed to an asynchronous adapter, the
    /// framework publishes the completion only after all registered
    /// buffer accesses have ended — not necessarily when `finish`
    /// is called.
    pub fn finish(self, reply: HostReplyOf<P>);

    /// Publishes a framework-level error.
    /// Consumes this `HostRequest`.
    pub fn finish_error(self, error: RequestError);
}
```

---

## `HostRequest::caller`

```rust
pub fn caller(&self) -> Caller;
```

**What it does.**
Returns the identity established by the framework during admission:
which kernelet instance submitted this request and which attachment it
targeted.

**Output.**
`Caller` — contains the instance identifier and attachment generation.
The backend uses this for authorization: checking that a vsock source
CID belongs to the caller, verifying that a block sector range is within
the caller's authorized limits.

**Relationships.**
- The `Caller` identity was validated by the host framework during
  admission.  The backend trusts it.

---

## `HostRequest::message`

```rust
pub fn message(&self) -> &HostRequestOf<P>;
```

**What it does.**
Borrows the host-local request value.
Buffer fields are `HostBuffer` handles — not DMA owners, not raw pointers,
not Rust slices into kernelet memory.

**Output.**
`&HostRequestOf<P>` — the host-local request type generated from the shared protocol
definition.  For block: `host::BlockRequest`.  For vsock: `host::VsockRequest`.

**Relationships.**
- The protocol defines `P::Request` and `P::Reply` independently.
- The borrow's lifetime is tied to `&self` — the backend cannot retain
  a reference to the message after the request is consumed.

---

## `HostRequest::finish`

```rust
pub fn finish(self, reply: HostReplyOf<P>);
```

**What it does.**
Publishes a successful completion carrying the protocol reply.
Consumes `self`; the `HostRequest` cannot be used afterward.

**Input.**
- `reply: HostReplyOf<P>` — the host-local value transferred as `P::Reply`.

**Completion timing.**
If the backend passed this request to an asynchronous adapter (such as
`BlockTarget::submit`), the framework publishes the completion only after
all registered buffer accesses have ended — not when `finish` is called.

**Relationships.**
- Each `HostRequest` must produce exactly one completion. A backend may
  complete it with `finish`, `finish_error`, or a successful `try_finish_pair`.

---

## `HostRequest::try_finish_pair`

Proposed Host framework interface for publishing two successful completions.

```rust
impl<P: Protocol> HostRequest<P> {
    /// Publishes two replies at one commit point. Neither completion is
    /// visible to its frontend before both have been published.
    ///
    /// Each input owns a pending request and the reply for that request.
    /// The requests must target distinct queues in the same Host framework.
    /// All registered Host accesses for both requests must have ended.
    ///
    /// On success, the framework consumes both requests and replies.
    /// On failure, it publishes neither completion, rolls back staged
    /// transfers, and returns both intact input pairs.
    ///
    /// # Context
    /// Sleepable Host worker context. Preparing transfers may allocate.
    /// The call never waits for a frontend action or ongoing I/O.
    pub fn try_finish_pair(
        first: (Self, HostReplyOf<P>),
        second: (Self, HostReplyOf<P>),
    ) -> Result<(), FinishPairError<P>>;
}

/// Rejected pair and the reason the framework could not publish it.
pub struct FinishPairError<P: Protocol> {
    pub first: (HostRequest<P>, HostReplyOf<P>),
    pub second: (HostRequest<P>, HostReplyOf<P>),
    pub reason: FinishPairFailure,
}

pub enum FinishPairFailure {
    /// Both requests target one queue, or belong to different Host frameworks.
    InvalidPair,

    /// At least one request still has a registered Host buffer access.
    AccessInFlight,

    /// A request was cancelled or its attachment was removed before commit.
    /// The reported reason for each affected request is `Cancelled` or `Removed`.
    /// `None` means that request had no such error at the time of the check.
    RequestUnavailable {
        first: Option<RequestError>,
        second: Option<RequestError>,
    },

    /// Preparing a reply's transfer failed, for example because a resource
    /// could not be granted to its recipient or staging exceeded a quota.
    TransferFailed(ErrorCode),
}
```

The two accepted requests already own completion slots. The framework stages
both replies and validates any transferred resource against its intended
recipient. Preparation reserves any destination capabilities provisionally
while the Host reply retains ownership of its resources. Commit moves those
resources only after the fallible checks have succeeded. At the commit point
the framework verifies both queue and attachment generations,
cancellation state, and the validity of the staged transfers. The commit
shares a synchronization boundary with `Queue::cancel`, attachment removal,
and completion dequeue. Both results and resource transfers become visible
before either completion can be taken. The framework records notification
causes for both queues and requests interrupt delivery after publication.

On failure, the caller still owns both completion rights. It finishes an
unavailable request with its terminal error and may return a live request to
its pending list. Availability can change after the failure is returned, so a
later publication checks it again. Rejected replies retain their resources
until the caller drops or reuses them. On success each queue reports the ID
and tag of its original request. The frontends may drain the results at
different times, and later removal still follows normal teardown.

---

## `HostRequest::finish_error`

```rust
pub fn finish_error(self, error: RequestError);
```

**What it does.**
Publishes an error completion.
Consumes `self`.

**Input.**
- `error: RequestError` — `Cancelled`, `Removed`, or `Framework`.

**Relationships.**
- Used when the backend cannot process the request (invalid operation,
  attachment removed).

---

## `Caller`

```rust
/// The authenticated identity of a request submitter.
pub struct Caller {
    /// The kernelet instance that submitted the request.
    pub instance: InstanceId,

    /// The attachment generation at the time of submission.
    pub attachment: AttachmentId,
}
```

**Relationships.**
- Returned by `HostRequest::caller`.
- The backend uses `Caller` for authorization decisions.

---

## `Rejected<P>`

```rust
/// Returned when `BlockTarget::submit` fails before taking ownership
/// of the request's buffers.
pub struct Rejected<P: Protocol> {
    /// The intact `HostRequest`, which can still be completed with
    /// `finish_error`.
    pub request: HostRequest<P>,

    /// Why the submission was rejected.
    pub reason: RejectionReason,
}
```

**Relationships.**
- Returned by `BlockTarget::submit` on failure.
- The backend calls `request.finish_error(...)` on the returned request.

---

## `RejectionReason`

```rust
pub enum RejectionReason {
    /// The sector or buffer range is outside the attachment's limits.
    OutOfRange,
    /// The attachment is read-only and the request is a write.
    ReadOnly,
    /// The attachment was removed.
    Removed,
    /// The buffer direction does not match the operation's required
    /// host access (e.g., a read submitted with a `ToDevice` buffer).
    InvalidDirection,
    /// The kernelet has exhausted its per-instance or host-wide
    /// resource quota for this attachment.
    QuotaExceeded,
}
```

---

## `BlockTarget`

```rust
/// Trusted adapter for submitting block operations to Linux.
/// Validates sector ranges and constructs Linux BIOs.
pub struct BlockTarget { /* private */ }

impl BlockTarget {
    /// Validates and submits a request within this target's authorized
    /// sector range.
    ///
    /// Consumes all buffer resources on success.  On failure, returns
    /// the intact request and reason.
    ///
    /// Publishes completion only after all BIOs, DMA, and any bounce
    /// copy-back have ended.
    ///
    /// # Context
    /// Non-sleeping for the submit call itself.  The underlying BIO
    /// submission may complete asynchronously.
    pub fn submit(
        &self,
        request: HostRequest<BlockProtocol>,
    ) -> Result<(), Rejected<BlockProtocol>>;
}
```

**Input.**
- `request: HostRequest<BlockProtocol>` — the request to submit.
  Consumed on success.

**Output.**
- `Ok(())`: the request has been converted to Linux BIOs and submitted.
  The wrapper retains pages and the device reference until all BIOs
  complete.
- `Err(Rejected)`: the request was not submitted.  The intact
  `HostRequest` is returned with a `RejectionReason`.

**Relationships.**
- This is the ownership boundary between safe backend code and the
  trusted Linux wrapper.
- Used by the block backend's sequencer to submit operations after
  ordering policy permits them.

---

## `Registry`

```rust
/// Registers backends for device attachments before kernelet start.
/// Owned by the host setup code.
pub struct Registry { /* private */ }

impl Registry {
    /// Registers a backend handler for a device attachment.
    ///
    /// Binds the attachment's protocol and configuration to the handler.
    /// Frontend `discover` and `open_queue` refer to this same attachment.
    ///
    /// Returns a `Registration` handle retained by the host setup code.
    /// Dropping the handle unregisters the backend and drains remaining
    /// in-flight requests through the teardown path.
    ///
    /// # Context
    /// Called during host initialization, before the kernelet starts.
    pub fn attach<P: Protocol>(
        &self,
        attachment: &Attachment,
        backend: Arc<dyn Backend<P>>,
    ) -> Result<Registration, RegistrationError>;
}
```

**Input.**
- `attachment: &Attachment` — an authorized device attachment configured
  by the holder.
- `backend: Arc<dyn Backend<P>>` — the handler for the attachment's protocol.
  Its `HostRequest<P>` carries the generated host message and accepts replies
  of type `HostReplyOf<P>`.

**Output.**
- `Ok(Registration)`: the backend is registered.  The framework will
  dispatch accepted requests to this handler.
- `Err(RegistrationError)`: the attachment is invalid, the protocol does
  not match, or this attachment already has a registered backend.

**Relationships.**
- Each attachment has at most one registered backend.
- `Registration` is a handle — dropping it stops dispatch to that
  backend.

---

## `Registration`

```rust
/// A handle representing a registered backend.
/// Dropping it unregisters the backend.
pub struct Registration { /* private */ }
```

**Relationships.**
- Returned by `Registry::attach`.
- Held by host setup code for the lifetime of the attachment.

---

## `RegistrationError`

```rust
pub enum RegistrationError {
    /// The attachment is not valid or has been removed.
    InvalidAttachment,
    /// The backend's protocol does not match the attachment's protocol.
    ProtocolMismatch,
    /// This attachment already has a registered backend.
    AlreadyRegistered,
}
```

---

## `InstanceId`

```rust
/// Identifies a kernelet instance.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InstanceId(pub u64);
```

---

## `AttachmentId`

```rust
/// Identifies an attachment generation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AttachmentId(pub u64);
```

**Relationships.**
- Both are fields of `Caller`, returned by `HostRequest::caller`.
