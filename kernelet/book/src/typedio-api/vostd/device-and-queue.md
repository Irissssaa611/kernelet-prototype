# Devices and Queues

```rust
//! Call discover::<P>() during driver initialization. Inspect each device
//! configuration before requesting a queue role, depth and features with
//! Device::open_queue.
//! Submit owned requests to a bounded queue and drain tagged results.
//! Install the local pending entry before try_submit. For interrupt
//! delivery, bind the line, drain initial work and call rearm_irq.
```

**Implementation scope** · Repository paths at `dcf1ae3c6`

| Area | Work | Interface and source |
|---|---|---|
| Discovery | Reuse | Enter host services through the existing vOSTD `svc()` accessor in `kernelet/vostd/src/abi.rs`. |
| Discovery | Adapt | Add enumeration and queue setup to Rust `Services` (`kernelet/vostd/src/abi.rs`), C `klet_services` (`kernelet/endovisor/kernelet.h`) and its initializer (`kernelet/endovisor/carrier.c`). Update both ABI versions together. |
| Discovery | New | Implement `discover`, `Device<P>`, queue options, roles, feature flags and errors below. The existing `Device` trait in `kernel/core/src/device/mod.rs` describes a kernel device node. A TypedIO handle represents a host-authorized attachment. |
| Queues and IRQs | Reuse | Use `klet_virq_raise` (`kernelet/endovisor/carrier.c`) for kicks and `irq::enter` (`kernelet/vostd/src/irq/mod.rs`) for local dispatch. vOSTD already links to `WaitQueue` in `ostd/src/sync/wait.rs`. |
| Queues and IRQs | Adapt | Port the `IrqLine` contract from `ostd/src/irq/top_half.rs` to vOSTD. Extend `kernelet/vostd/src/vcpu.rs` to dispatch pending line identities as well as requesting rescheduling. |
| Queues and IRQs | New | Implement the typed queue, request identities, completions, cancellation, event flags, source binding and rearming below. The existing `VIRQ_LINES` bit carries no queue identity. |

## Discovery

The service table version is a boot prerequisite.
`init_tables` already asserts it before `svc()` can be used.
`Incompatible` here covers the TypedIO binding negotiated through a valid table.
Check availability before using the accessor.
Capture the live set under the registry lock, retain generation references and
validate the immutable configuration before exposing any handle.
Removal after that snapshot can still make `open_queue` fail.
Dropping a device releases the snapshot reference. Open queues retain their own references.

```rust
/// Returns every attachment whose protocol matches `P` and whose schemas
/// match the frontend's compiled types.
///
/// Skip unrelated protocol IDs and removed generations. An empty snapshot
/// means no live attachment of this protocol. For a matching ID compare
/// the TypedIO ABI, all three Message::SCHEMA values and the complete
/// canonical descriptors including direction and access hooks. Any mismatch
/// returns Incompatible and discards the partial snapshot. An offline
/// service returns Unavailable. Allocation failure returns NoResources.
///
/// # Context
/// Sleepable.  May allocate.  Must not run under a spin-lock or with
/// interrupts disabled.
pub fn discover<P: Protocol>() -> Result<Vec<Device<P>>, DiscoverError>;

/// Failure to enumerate attachments during discovery.
pub enum DiscoverError {
    /// The discovery service is not available (e.g., called before
    /// the kernelet's device attachments are initialized).
    Unavailable,
    /// A matching protocol uses an incompatible ABI or transfer schema.
    Incompatible,
    /// Insufficient storage for the snapshot.
    NoResources,
}
```

## Opening a queue

```rust
/// An attachment authorized for the current kernelet.
/// Carries a validated configuration snapshot and the authority to
/// open queues against that attachment.
///
/// A `Device<P>` is a capability: possessing it grants access to the
/// attachment.  A resource identifier alone is never sufficient.
pub struct Device<P: Protocol> { /* private */ }

impl<P: Protocol> Device<P> {
    /// Returns the validated configuration snapshot for this attachment
    /// generation.
    ///
    /// Borrow this snapshot without sleeping. Respect its limits on every
    /// request. The snapshot can outlive removal.
    pub fn config(&self) -> &P::Config;

    /// Opens a bounded request queue on this device attachment.
    ///
    /// Reserves completion credits — one reply slot for each request
    /// the queue can accept — so a full reply queue cannot block
    /// cleanup of an earlier request.
    ///
    /// The returned `Queue<P>` is bound to this attachment's protocol
    /// and generation for its entire lifetime.
    ///
    /// Request options.role and options.features with at most options.depth
    /// credits. A failure leaves the handle usable for another attempt.
    ///
    /// # Errors
    /// Removed indicates a stale generation. InvalidOptions covers zero
    /// depth or an invalid role. Busy means the role is already reserved.
    /// UnsupportedFeatures rejects the entire requested feature set.
    /// This includes omitting mandatory FLUSH on a writable Block attachment.
    /// NoResources means even one slot cannot be reserved. Success grants
    /// exactly the requested features and 1..=options.depth slots. Read
    /// Queue::depth before allocating local state. Each attachment permits
    /// one queue per role until the previous queue has retired.
    ///
    /// # Context
    /// Sleepable.  May allocate and may sleep.  Must not run under a
    /// spin-lock or with interrupts disabled.  Call during driver
    /// initialization, outside the submission path.
    pub fn open_queue(
        &self,
        options: QueueOptions,
    ) -> Result<Queue<P>, OpenError>;
}
```

## Roles, features and errors

```rust
/// Fixed for the lifetime of the queue. The host checks the role on every submission.
pub enum QueueRole {
    /// Block requests and their completions.
    General,
    /// Vsock SendControl requests only.
    Tx,
    /// Vsock ReceiveEvent requests only.
    Rx,
}

/// Requests one bounded queue from Device::open_queue.
pub struct QueueOptions {
    /// Reject roles that the attachment does not provide or has already opened.
    pub role: QueueRole,

    /// Requested maximum number of in-flight requests.
    /// The host may grant fewer. Size frontend tables using Queue::depth.
    pub depth: u32,

    /// Operations the frontend intends to use.
    /// Block supports FLUSH where persistence is available. Vsock uses
    /// an empty mask. Reject unknown bits with UnsupportedFeatures.
    pub features: QueueFeatures,
}

bitflags::bitflags! {
    /// Operations requested when opening a queue.
    pub struct QueueFeatures: u32 {
        /// The frontend may submit `BlockRequest::Flush`.
        const FLUSH = 1 << 0;
    }
}

/// Reason Device::open_queue could not reserve a usable queue.
pub enum OpenError {
    /// The attachment was removed between discovery and opening.
    Removed,
    /// A requested feature is unsupported or a required feature is absent.
    UnsupportedFeatures,
    /// Depth is zero or the protocol does not provide this role.
    InvalidOptions,
    /// Another queue still owns the role.
    Busy,
    /// Insufficient local or host resources to reserve even one credit.
    NoResources,
}
```

## Submission and completion

Share a queue across vCPUs through `Arc<Queue<P>>`.
The queue is `Send + Sync`. Keep only trusted records and thread-safe retained
owners in shared slots. Construct the frontend reply on the popping thread.
Use one drain worker per queue to preserve dispatch order.
See the [slot transitions](../../design/proposals/2026-11-08-typed-io-review.md#from-a-rust-value-to-an-accepted-request).

Reserve a local staging entry before capture. If all entries are busy,
record demand for a capacity notification under the same lock as the failed check.
Releasing the first entry after that failure must latch `CAPACITY_AVAILABLE`
and schedule delivery even when no host slot changed.
Merge local and host causes in `take_events`. Serialize the local check and
rearm with local publication, and perform the host check-and-arm inside
that interval. Return false if either side has work.
A pop racing service return may free a host slot before the submitting
thread releases its local staging entry. Never reuse a borrowed entry.

```rust
/// A bounded request/completion queue for one device attachment.
/// Created by `Device::open_queue`; its protocol and attachment
/// generation are fixed.
pub struct Queue<P: Protocol> { /* private */ }

impl<P: Protocol> Queue<P> {
    /// Returns the immutable number of credits granted at open.
    /// Non-sleeping. Unread results still consume credits.
    pub fn depth(&self) -> u32;

    /// Accepts an owned request and a frontend-chosen tag.
    ///
    /// Returns a `RequestId` on success.  Completion can arrive on
    /// another vCPU before this call returns — the caller MUST install
    /// the tag into its local pending table before calling `try_submit`.
    ///
    /// Keep tag unique until the completion is popped. Acceptance retains DMA
    /// resources. Use the returned ID for cancel and the tag for dispatch. On
    /// rejection all provisional references are released and the error owns
    /// the original request. Remove the local entry because no completion
    /// follows.
    ///
    /// # Context
    /// Non-sleeping.  Does not allocate.  May run under a spin-lock.
    ///
    /// # Errors
    /// WouldBlock means no free staging or queue slot. Retry on
    /// CAPACITY_AVAILABLE. Check removal and duplicate tags before capacity.
    /// On removal return Rejected(_, Removed) even when full.
    /// DuplicateTag means the tag is still outstanding. Rejected carries
    /// the admission failure, including invalid access, quota or removal.
    /// See [RejectionReason](../framework/backend-api.md#caller-identity-and-rejection).
    /// Cancelled is reserved for the adapter after queue acceptance.
    ///
    /// # Cancel safety
    /// A live queue receives one result after the owner relinquishes the
    /// request and all accesses end. Cancellation alone cannot free a slot.
    /// Dropping the `RequestId` does not cancel the request or release
    /// its buffers. Dropping the last queue handle stops new submissions,
    /// disables delivery and starts asynchronous removal of remaining work.
    /// A preallocated vOSTD worker takes over orphaned slots, polls
    /// retirement independently of the disabled driver route and discards
    /// replies through their resource hooks. Release local DMA owners only
    /// after retirement. Defer role reuse until cleanup finishes.
    /// Closing either vsock queue also removes its attachment. The sibling
    /// retains delivery for REMOVED and final results while still held.
    pub fn try_submit(
        &self,
        request: P::Request,
        tag: RequestTag,
    ) -> Result<RequestId, SubmitError<P::Request>>;

    /// Pops the oldest published completion, regardless of submission order.
    /// Append to the ready FIFO under the queue lock with release ordering.
    /// Acquire before reading. Concurrent pops remove distinct entries.
    ///
    /// Returns `None` when no completion is currently available.
    ///
    /// The returned Completion carries the original ID and tag. Popping frees
    /// the slot. On None, interrupt-driven workers must still call rearm_irq.
    ///
    /// # Context
    /// Non-sleeping.  Does not allocate.
    pub fn try_pop_completion(&self) -> Option<Completion<P::Reply>>;

    /// Requests cancellation of an in-flight request.
    ///
    /// Returns as soon as the cancellation is recorded.  Does not wait
    /// for host access to end and does not establish quiescence.
    /// Success claims Cancelled under the queue lock. It cannot undo
    /// issued writes or a control message already routed to a peer.
    /// A prior terminal claim (including another cancel) returns InvalidId.
    /// A live queue receives the winning result after all accesses end.
    ///
    /// Pass the ID returned by try_submit on this queue. InvalidId covers
    /// unknown, completed and stale-generation IDs. Drain the final result
    /// before reusing buffers.
    ///
    /// # Context
    /// Non-sleeping.
    pub fn cancel(&self, id: RequestId) -> Result<(), CancelError>;
}
```

## Interrupt delivery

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
    /// Keep line and its callback registration alive through unbind_irq.
    /// InvalidLine means a stale line. AlreadyBound requires unbinding first.
    /// NoResources leaves the source unbound with all causes preserved.
    ///
    /// # Context
    /// Sleepable.
    pub fn bind_irq(&self, line: &IrqLine) -> Result<(), BindError>;

    /// Invalidates the host notification route and its generation.
    /// After this call, stale notifications cannot reach this queue.
    ///
    /// The frontend MUST drain remaining completions before calling
    /// `unbind_irq`. Keep a shared line alive until the last unbind.
    /// Pending callbacks for other sources on that line must survive.
    ///
    /// Returns NotBound if no route exists. Successful return synchronizes
    /// with outstanding dispatch.
    ///
    /// # Context
    /// Sleepable.  Must not be called from inside the IRQ callback.
    pub fn unbind_irq(&self) -> Result<(), BindError>;
}

/// Proposed vOSTD port of the native OSTD line contract.
/// The current virtual interrupt path supplies a privilege level only.
/// Use vostd::cpu::PrivilegeLevel for the first port. Deferred delivery
/// from a guard drop has kernel privilege and no saved trap frame.
pub struct IrqLine { /* private */ }

impl IrqLine {
    /// Allocate a virtual line during sleepable setup. Use the existing
    /// vOSTD Error::NotEnoughResources when no line is available.
    pub fn alloc() -> Result<Self, Error>;

    /// Register in sleepable context before binding. Callbacks receive
    /// the interrupted privilege level with local interrupts disabled and must
    /// not block. Schedule the worker and return. Keep this handle alive
    /// through the last unbind. Dropping it removes its callbacks.
    pub fn on_active<F>(&mut self, callback: F)
    where
        F: Fn(PrivilegeLevel) + Send + Sync + 'static;
}

impl<P: Protocol> Queue<P> {
    /// Atomically takes and clears pending `QueueEvents` flags.
    /// Leaves completion records and the attachment's removed state
    /// unchanged.
    ///
    /// Call before draining and rearming. Repeated causes coalesce.
    ///
    /// # Context
    /// Non-sleeping.
    pub fn take_events(&self) -> QueueEvents;

    /// Enables notifications only if no completions or unhandled causes
    /// remain.
    ///
    /// Returns `false`, leaving notifications suppressed, if more work
    /// needs service.  The check and enabling share the host lock used
    /// for publication — work published after a successful rearm will
    /// request a new interrupt.
    ///
    /// Call only on a bound queue. An unbound queue returns false.
    /// After removal continue until every accepted tag has retired.
    ///
    /// # Context
    /// Non-sleeping.
    pub fn rearm_irq(&self) -> bool;
}
```

## Request identities and results

```rust
/// A frontend-chosen correlation value.  Carries no memory authority.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RequestTag(pub u64);

/// An opaque framework identity containing the queue generation and
/// a non-reused request sequence number.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RequestId(/* private */);

/// One final result removed by Queue::try_pop_completion.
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

## Errors and event flags

```rust
/// Rejection from try_submit. Every variant returns the original request.
pub enum SubmitError<R> {
    /// The queue is full.  Retry after `CAPACITY_AVAILABLE`.
    WouldBlock(R),

    /// Admission refused. Do not wait for a capacity event for this
    /// error, even for QuotaExceeded. No completion follows.
    Rejected(R, RejectionReason),

    /// The tag is preparing, in flight or awaiting a pop on this queue.
    DuplicateTag(R),
}

/// Framework failure reported in Completion::result after access ends.
#[derive(Clone, Copy)]
pub enum RequestError {
    /// `Queue::cancel` was called and all host accesses have ended.
    Cancelled,

    /// Removal won the terminal claim before finish or cancellation.
    Removed,

    /// The framework could not deliver a protocol reply.
    Framework(ErrorCode),
}

/// Framework failure after acceptance.
#[derive(Clone, Copy)]
pub enum ErrorCode {
    /// A bounded allocation or transfer budget was exhausted.
    NoResources,
    /// A reply resource could not be imported by the recipient.
    TransferFailed,
    /// A handler dropped its request without finishing it.
    Abandoned,
}

/// Failure to record cancellation of a queue request.
pub enum CancelError {
    /// The `RequestId` is not recognised (already completed, never
    /// existed, or from a different queue generation).
    InvalidId,
}

bitflags::bitflags! {
    /// Coalesced causes returned by Queue::take_events.
    pub struct QueueEvents: u8 {
        /// One or more completions were published.  Drain with
        /// `try_pop_completion`.  This flag is a hint, not a count.
        const COMPLETION_AVAILABLE = 1 << 0;

        /// A full queue gained a free slot by pop or preparation rollback,
        /// or local staging became available. Retry `try_submit`.
        const CAPACITY_AVAILABLE = 1 << 1;

        /// Latched once per queue on removal, even when full or unbound.
        /// The attachment no longer accepts requests.
        /// Accepted requests still require final completion.
        const REMOVED = 1 << 2;
    }
}

/// Failure to install or remove an interrupt route.
pub enum BindError {
    /// Allocation or route quota exhausted during binding.
    NoResources,
    /// The IRQ line's generation is invalid.
    InvalidLine,
    /// This queue is already bound to an IRQ line.
    AlreadyBound,
    /// This queue is not bound to an IRQ line.
    NotBound,
}
```
