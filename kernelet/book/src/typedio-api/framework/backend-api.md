# Backend API

```rust
//! Register a backend with Registry::attach before startup. Each handle
//! invocation transfers one completion right to the handler. Finish it
//! locally or move it into a sequencer or adapter.
```

**Implementation scope** · Repository paths at `dcf1ae3c6`

| Work | Interface and source |
|---|---|
| Reuse | Use `klet_owns_frame` in `kernelet/endovisor/sandbox.c` to check membership in a live grant. A positive lookup alone gives no lifetime guarantee. |
| Adapt | Change grant teardown at `kernelet/endovisor/sandbox.c` to defer freeing while host leases exist. Connect dispatch to the [service table](../vostd/device-and-queue.md) and keep the backend alive through retirement. |
| New | All host declarations below, including the registry, authenticated caller, request handles, pair gate, bounded buffer access and pipe control. Generate the companion types from the [message contract](../protocols/common.md). |

## Dispatch and completion

```rust
/// Host-local views generated from the protocol's shared message types.
pub type HostRequestOf<P> = <<P as Protocol>::Request as Message>::Host;
/// Host-side representation transferred into a frontend reply.
pub type HostReplyOf<P> = <<P as Protocol>::Reply as Message>::Host;

/// Handles accepted operations for a registered device.
/// One implementation per device attachment.
pub trait Backend<P: Protocol>: Send + Sync {
    /// Called once on a host worker for each request that reaches dispatch.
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
    /// Block and vsock TX queues serialize handler entry in acceptance
    /// order. The framework retires requests canceled before dispatch.
    /// An asynchronous handoff allows earlier requests to finish later.
    fn handle(&self, request: HostRequest<P>);

    /// Revisit parked work after cancellation, queue closure, pipe drain
    /// or removal.
    /// The framework schedules this coalesced worker without service locks,
    /// even if no further request arrives. A change during a scan schedules
    /// another pass. Removal sets removed even with zero pending requests.
    /// Detach stopped requests under the backend lock and finish outside it.
    /// On removal also tear down connections and wake surviving peers.
    /// A handler inserting work must check stop_reason after insertion under
    /// the same backend lock so a concurrent scan cannot miss the request.
    /// stop_reason reads an acquire snapshot of the published stop flag
    /// without taking a queue lock. A pair rollback repeats the insertion
    /// check whenever it returns a live receive to the pool.
    fn maintain(&self, removed: bool);
}

/// Owns an accepted operation and its right to complete.
/// Cannot be cloned and cannot be completed twice.
pub struct HostRequest<P: Protocol> { /* private */ }

impl<P: Protocol> HostRequest<P> {
    /// Returns the authenticated identity of the submitting kernelet
    /// instance and attachment.
    ///
    /// Non-sleeping. Use the returned Caller to authorize the operation
    /// independently of any source identity in the message.
    pub fn caller(&self) -> Caller;

    /// Snapshot the winning Cancelled or Removed claim without sleeping.
    /// None permits an attempt to proceed. The adapter rechecks under the
    /// queue lock before starting access. A later claim still wins over
    /// an uncommitted finish. Release owner state even after a stop.
    pub fn stop_reason(&self) -> Option<RequestError>;

    /// Borrows the captured message and its bounded host resource
    /// handles.
    ///
    /// Non-sleeping. The borrow ends before finish or transfer to an adapter.
    /// Each Block slice becomes a HostBuffer with a request-scoped
    /// lease. Only the trusted target can start Linux I/O on that lease.
    pub fn message(&self) -> &HostRequestOf<P>;

    /// Publishes a successful result carrying the protocol reply.
    /// Consumes this `HostRequest`.
    ///
    /// If the request was passed to an asynchronous adapter, the
    /// framework publishes the completion only after all registered
    /// buffer accesses have ended — not necessarily when `finish`
    /// is called.
    ///
    /// Call from the backend worker with the host companion of P::Reply. The
    /// framework stages all imports before committing the reply. Failed
    /// staging yields Framework(TransferFailed) and releases staged resources.
    /// Queue::try_pop_completion adopts committed grants without allocation. A prior stop claim discards the reply.
    /// Dropping an unfinished request claims Framework(Abandoned).
    /// Return Ok when the protocol reply wins the terminal claim. Err
    /// reports the winning framework error. The queue retains its own
    /// copy for delivery. Publication still waits for outstanding accesses.
    pub fn finish(self, reply: HostReplyOf<P>) -> Result<(), RequestError>;

    /// Publishes a framework-level error.
    /// Consumes this `HostRequest`.
    ///
    /// Call from the backend worker with Cancelled, Removed or a Framework
    /// error. Use Cancelled or Removed only to acknowledge an existing
    /// stop claim. Never overwrite a prior winner, including on Drop.
    /// The queue reports the error only after the last access ends.
    pub fn finish_error(self, error: RequestError);
}
```

## Paired publication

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
    /// Reserve and validate all four endpoint imports before the shared
    /// commit for vsock. Neither pop can subsequently fail import.
    /// On failure, it publishes neither completion, rolls back staged
    /// transfers, and returns both intact input pairs.
    ///
    /// Use the same gate for all retries and concurrent aborts. Pass first and
    /// second in recipient order. Hold no router lock. On failure inspect
    /// FinishPairFailure, finish unavailable inputs and return live receives
    /// to their pending lists.
    ///
    /// # Context
    /// Sleepable Host worker context. Preparing transfers may allocate.
    /// The call never waits for a frontend action or ongoing I/O.
    pub fn try_finish_pair(
        gate: &PairGate,
        first: (Self, HostReplyOf<P>),
        second: (Self, HostReplyOf<P>),
    ) -> Result<(), FinishPairError<P>>;
}

/// Rejected pair and the reason the framework could not publish it.
///
/// Both unconsumed input pairs and the cause of failed publication.
pub struct FinishPairError<P: Protocol> {
    /// First request and its unpublished reply.
    pub first: (HostRequest<P>, HostReplyOf<P>),
    /// Second request and its unpublished reply.
    pub second: (HostRequest<P>, HostReplyOf<P>),
    /// Failure that prevented paired publication.
    pub reason: FinishPairFailure,
}

/// One gate per connection attempt, owned by the router.
pub struct PairGate { /* private */ }

impl PairGate {
    /// Create an open gate before staging. Keep it across retryable failures.
    pub fn new() -> Self;

    /// Atomically abort an open gate. Return true if publication is now
    /// impossible, including an earlier abort. False means both results
    /// committed and the caller must reset the established pipes.
    /// Nonblocking. Never waits for staging or for a peer to drain.
    pub fn abort(&self) -> bool;
}

/// Reason try_finish_pair returned both pairs without publishing.
pub enum FinishPairFailure {
    /// Gate already aborted or committed. Both input pairs are returned.
    GateClosed,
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

## Caller identity and rejection

```rust
/// The authenticated identity of a request submitter.
pub struct Caller {
    /// The kernelet instance that submitted the request.
    pub instance: InstanceId,

    /// The attachment generation at the time of submission.
    pub attachment: AttachmentId,
}

/// Returned when `BlockTarget::submit` fails before taking ownership
/// of the request's buffers.
pub struct Rejected<P: Protocol> {
    /// The intact `HostRequest`, which can still be completed with
    /// `finish_error`.
    pub request: HostRequest<P>,

    /// Why the submission was rejected.
    pub reason: RejectionReason,
}

/// Admission or adapter failure before ownership transfer.
pub enum RejectionReason {
    /// The operation is invalid for this queue role.
    InvalidRole,
    /// A required queue feature was not negotiated.
    UnsupportedFeature,
    /// Invalid encoding, stale buffer generation or unauthorized resource.
    InvalidResource,
    /// Operation lost to cancellation before adapter handoff.
    Cancelled,
    /// The sector or buffer range is outside the attachment's limits.
    OutOfRange,
    /// The attachment is read-only and the request is a write.
    ReadOnly,
    /// A required attachment was removed.
    Removed,
    /// The buffer direction does not match the operation's required
    /// host access (e.g., a read submitted with a `ToDevice` buffer).
    InvalidDirection,
    /// The kernelet has exhausted its per-instance or host-wide
    /// resource quota for this attachment.
    QuotaExceeded,
}
```

## Host buffer access

```rust
/// Host-local copy failure. Only private memory may be passed as a slice.
pub enum BufferError {
    /// The request stopped or the operation lacks the required direction.
    AccessDenied,
    /// The requested copy exceeds the authorized subrange.
    InvalidArgs,
    /// The bounded copy faulted after possible partial progress.
    PageFault,
}

/// Host companion of a prepared DMA slice. Its origin is the first
/// byte of the slice. Never expose references into shared memory.
pub struct HostBuffer { /* private */ }

impl HostBuffer {
    /// Return the authorized byte length without sleeping.
    pub fn len(&self) -> usize;

    /// Copy exactly dst.len() bytes from a Write source into private memory.
    /// In worker context acquire an access guard before copying. A stopped
    /// request returns AccessDenied, as does reading a Read destination.
    /// InvalidArgs means offset or length exceeds the slice. A copy fault
    /// returns PageFault and leaves the destination unspecified.
    pub fn copy_from_guest(&self, offset: usize, dst: &mut [u8]) -> Result<(), BufferError>;

    /// Copy src into a Read destination in worker context under the same
    /// guard and bounds checks. A Write source or stopped request returns
    /// AccessDenied. InvalidArgs rejects the range before copying. PageFault
    /// can leave a partial destination and must fail the read.
    pub fn copy_to_guest(&self, offset: usize, src: &[u8]) -> Result<(), BufferError>;
}
```

## Host pipe control

The backend keeps control of each pipe. Only the [data endpoints](../vostd/byte-pipe.md)
can cross into a kernelet. See the [vsock router](../drivers/vsock.md#backend) for paired delivery.

```rust
impl Attachment {
    /// Allocate one initialized pipe in a sleepable host worker. Charge
    /// this initiating attachment and the global pool. Authorize peer
    /// against both live generations. The producer belongs to the
    /// initiator when outbound is true and to peer otherwise. Bind the
    /// consumer to the opposite recipient. Transfer checks both grants.
    /// Reject zero or excessive capacity with OutOfRange, a stale peer
    /// with Removed, denied access with InvalidResource and insufficient
    /// budget or memory with QuotaExceeded. Failure rolls back all charges.
    pub fn create_pipe(
        &self,
        peer: &Attachment,
        capacity: u32,
        outbound: bool,
    ) -> Result<(host::Producer, host::Consumer, PipeControl), RejectionReason>;
}

/// Host-local authority to close or reset a pipe.
/// Created alongside the data endpoints during pipe creation.
/// Not exchangeable — stays in the host.
///
/// The creating backend retains this handle. Dropping it releases control
/// authority without closing either endpoint.
pub struct PipeControl { /* private */ }

impl PipeControl {
    /// Non-sleeping. A direction terminates on reset, consumer close or
    /// producer close with no published bytes left. Return true once
    /// terminal and all access guards and pending grants have drained.
    /// Schedule Backend::maintain for the creator on this transition
    /// so it can reap the connection.
    pub fn is_drained(&self) -> bool;

    /// Rejects new producer reservations and later commits.
    /// Already-published bytes drain normally; the consumer sees
    /// end-of-file after they are exhausted.
    ///
    /// Non-sleeping. Retain storage until active transfers end.
    pub fn close_producer(&self);

    /// Rejects new consumer reservations and outstanding consumer commits.
    /// Reject further producer publication and wake writers with CONSUMER_CLOSED.
    ///
    /// Non-sleeping. Retain storage until active transfers end.
    pub fn close_consumer(&self);

    /// Rejects new reservations on both sides and discards all
    /// queued data.
    ///
    /// Non-sleeping. Retain storage until active transfers end.
    pub fn reset(&self);
}
```

## Registration and identity

Trusted setup owns the registry and constructs attachments after checking
configuration, access policy and quotas. Give the Block backend its matching
target and the shared vsock router retained references to both attachments.
Index them by the authenticated `(InstanceId, AttachmentId)`.
A retained attachment keeps metadata alive without extending admission.
Use host-wide unique attachment generations for lock ordering.
Every target handoff must verify the request belongs to that exact attachment,
even when another target exposes an identical range.
Reject a mismatch with `InvalidResource` before issuing any I/O.

```rust
/// Host setup capability for one validated device generation. Configuration,
/// target or routing policy and budgets are immutable while registered.
pub struct Attachment { /* private */ }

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
    /// Drop closes admission and schedules removal without waiting for I/O.
    /// Retain the backend and module through the final maintenance pass
    /// and last adapter release.
    ///
    /// Pass the authorized attachment and retain the returned registration
    /// while backend serves it. In sleepable setup, expect InvalidAttachment
    /// for a stale attachment, ProtocolMismatch for a different protocol or
    /// AlreadyRegistered for a duplicate binding. NoResources covers
    /// allocation or budget failure. Publish only a complete binding.
    /// ProtocolMismatch includes schema, validator and role mismatches.
    ///
    /// # Context
    /// Called during host initialization, before the kernelet starts.
    pub fn attach<P: Protocol>(
        &self,
        attachment: &Attachment,
        backend: Arc<dyn Backend<P>>,
    ) -> Result<Registration, RegistrationError>;
}

/// A handle representing a registered backend.
/// Dropping it unregisters the backend.
pub struct Registration { /* private */ }

/// Reason Registry::attach could not install the backend.
pub enum RegistrationError {
    /// Unable to reserve registration state.
    NoResources,
    /// The attachment is not valid or has been removed.
    InvalidAttachment,
    /// The backend's protocol does not match the attachment's protocol.
    ProtocolMismatch,
    /// This attachment already has a registered backend.
    AlreadyRegistered,
}

/// Identifies a kernelet instance.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct InstanceId(pub u64);

/// Identifies an attachment generation.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct AttachmentId(pub u64);
```

## Commit ordering

Each attempt uses one gate. Stage outside its lock. Under the gate lock,
check that it is open, acquire both attachment locks in increasing ID order,
then queue locks in increasing attachment and queue ID order. Take each
distinct lock once. Recheck both generations, stop claims, credits and
recipient grants while locked. Defer kicks and destruction until unlock.
Commit both
replies and close the gate as committed before releasing any lock. Failure
leaves an open gate available for retry unless abort already won. The caller
holds a reference to the gate throughout staging and never holds a router
lock across the call.
