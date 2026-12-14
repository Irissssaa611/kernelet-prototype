# Backend API

## `Backend<R>` trait

```rust
/// Handles accepted operations for a registered device.
/// One implementation per device attachment.
pub trait Backend<R>: Send + Sync {
    /// Called once per accepted request on a host worker thread.
    ///
    /// The handler receives an owned `HostRequest<R>` and may:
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
    fn handle(&self, request: HostRequest<R>);
}
```

**Input.**
- `request: HostRequest<R>` — owns the accepted operation and the right
  to produce exactly one completion.

**Relationships.**
- Registered per-attachment before the kernelet starts.
- `HostRequest::finish` and `finish_error` consume the request.

---

## `HostRequest<R>`

```rust
/// Owns an accepted operation and its right to complete.
/// Cannot be cloned and cannot be completed twice.
pub struct HostRequest<R> { /* private */ }

impl<R> HostRequest<R> {
    /// Returns the authenticated identity of the submitting kernelet
    /// instance and attachment.
    pub fn caller(&self) -> Caller;

    /// Borrows the captured message and its bounded host resource
    /// handles.
    pub fn message(&self) -> &R;

    /// Publishes a successful result carrying the protocol reply.
    /// Consumes this `HostRequest`.
    ///
    /// If the request was passed to an asynchronous adapter, the
    /// framework publishes the completion only after all registered
    /// buffer accesses have ended — not necessarily when `finish`
    /// is called.
    pub fn finish(self, reply: R);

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
pub fn message(&self) -> &R;
```

**What it does.**
Borrows the host-local request value.
Buffer fields are `HostBuffer` handles — not DMA owners, not raw pointers,
not Rust slices into kernelet memory.

**Output.**
`&R` — the host-local request type generated from the shared protocol
definition.  For block: `host::BlockRequest`.  For vsock: `host::VsockRequest`.

**Relationships.**
- The type `R` is the host-local companion of `P::Request`.
- The borrow's lifetime is tied to `&self` — the backend cannot retain
  a reference to the message after the request is consumed.

---

## `HostRequest::finish`

```rust
pub fn finish(self, reply: R);
```

**What it does.**
Publishes a successful completion carrying the protocol reply.
Consumes `self`; the `HostRequest` cannot be used afterward.

**Input.**
- `reply: R` — the protocol reply value.

**Completion timing.**
If the backend passed this request to an asynchronous adapter (such as
`BlockTarget::submit`), the framework publishes the completion only after
all registered buffer accesses have ended — not when `finish` is called.

**Relationships.**
- Each `HostRequest` must produce exactly one completion via `finish` or
  `finish_error`.  Calling neither leaves the request charged against
  outstanding work and prevents retirement.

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

## `Rejected<R>`

```rust
/// Returned when `BlockTarget::submit` fails before taking ownership
/// of the request's buffers.
pub struct Rejected<R> {
    /// The intact `HostRequest`, which can still be completed with
    /// `finish_error`.
    pub request: HostRequest<R>,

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
        request: HostRequest<host::BlockRequest>,
    ) -> Result<(), Rejected<host::BlockRequest>>;
}
```

**Input.**
- `request: HostRequest<host::BlockRequest>` — the request to submit.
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
        backend: Arc<dyn Backend<HostRequestOf<P>>>,
    ) -> Result<Registration, RegistrationError>;
}
```

**Input.**
- `attachment: &Attachment` — an authorized device attachment configured
  by the holder.
- `backend: Arc<dyn Backend<...>>` — the handler implementation.
  `HostRequestOf<P>` resolves to the host-local request type generated
  for `P::Request`.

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