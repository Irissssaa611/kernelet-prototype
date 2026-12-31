# Block Driver

```rust
//! Discover BlockProtocol attachments and check BlockConfig before opening
//! a general queue. Submit Read, Write or a negotiated Flush. Drain
//! Completion<BlockReply> by tag.
```

**Implementation scope** · Repository paths at `dcf1ae3c6`

| Work | Interface and source |
|---|---|
| Reuse | Keep the `BlockDevice` trait unchanged and use `register` and `unregister` in `kernel/core/comps/block/src/lib.rs`. Retain the original `SubmittedBio` and call its existing `complete` method. |
| Adapt | Propagate [DMA preparation](../vostd/dma.md#allocation-and-mapping) failures through segment construction and page-cache callers. Handle failures in `BioSegment::alloc_inner`, `BioSegment::new_from_segment` and `BioSegmentPool::new` instead of calling `unwrap()`. |
| New | Implement a TypedIO driver for `BlockDevice`, the [block protocol](../protocols/block.md), the staging pool and the adapter between `BioType` and `BlockRequest`. The borrowed `BioSegment::dma_slice()` wraps a `DmaBuffer`. Submit a separately owned staging slice. |

## Frontend

The proposed implementation below specializes the existing trait in
`kernel/core/comps/block/src/lib.rs`. The driver owns one queue, a bounded FIFO
and the tag table for one attachment. Keep the registry API unchanged.

```rust
/// One whole disk. Keep its identity stable through removal.
struct TypedIoBlockDevice { /* private */ }

impl BlockDevice for TypedIoBlockDevice {
    /// Reserve a FIFO position and storage for bio without waiting for I/O.
    /// Validate and stage outside the FIFO lock. Publish only if still live.
    /// TooBig rejects size limits, IsFull means no local credit, and Refused
    /// covers removal, unsupported operations and failed preparation.
    /// On error release the position and never complete bio. On success the
    /// driver owes one completion, even if host admission later fails.
    fn enqueue(&self, bio: SubmittedBio) -> Result<(), BioEnqueueError>;

    /// Return the checked sector count and staging limit calculated below.
    fn metadata(&self) -> BlockDeviceMeta;

    /// Return the stable local disk name, including while draining.
    fn name(&self) -> &str;

    /// Return the same local identifier used by register and unregister.
    fn id(&self) -> DeviceId;
}
```

**Publication.** In sleepable initialization, [discover the disk](../vostd/device-and-queue.md#discovery)
and reject a capacity that cannot fit `BlockDeviceMeta::nr_sectors`.
Open the queue, prepare the pool, bind the IRQ and start the drain worker before
`register` makes the disk visible. On failure unwind in reverse order.
A duplicate ID leaves the existing registration intact. Expose the assigned
extent as one disk with the default partition hooks in the first implementation.

Open `General` with `FLUSH` for writable disks.
Omission or lack of support returns `OpenError::UnsupportedFeatures`.
The initial read-only driver requests an empty mask and refuses local writes
and unnegotiated flushes with `BioEnqueueError::Refused`.

Use 512-byte sector numbers relative to the authorized disk range.
For a partition BIO, add `sid_offset` to the logical start exactly once.
For merged requests, `BioRequest::sid_range()` already includes this offset.
For example, sector 8 on a partition starting at 128 becomes 136 on the queue.
Only the host adds the authorized base of 4096 to reach sector 4232.

Reserve one staging slot per granted queue credit.
Prepare each slot with [`prepare_for_host`](../vostd/dma.md#allocation-and-mapping) before sharing it.
For a page size P and per-slot budget L, use
`M = floor(min(L, max_transfer_bytes) / P) * P`.
Require `M >= P`, `P % block_size == 0` and `max_segment_bytes >= P`.
Advertise `min(max_segments, M / P)` segments.
Validate the total separately because one original segment can span multiple pages.
Pack in BIO order and require `ceil(bytes / P) <= max_segments` and `bytes <= M`.
Use checked arithmetic throughout. Map oversize to `TooBig`, a full local FIFO
to `IsFull` and other local validation or staging errors to `Refused`.
Capture writes before `BlockDevice::enqueue` succeeds and retain the original BIO through completion.

### FIFO and completion state

Use one preallocated slot per local credit. The FIFO holds slot indices in reservation order. Reserve capacity for all indices at setup.
Use the index as `RequestTag` on this queue and keep the slot until all host access and local copy-back end.

```rust
/// Proposed private state under the frontend FIFO lock.
struct SubmissionState {
    accepting: bool,
    order: VecDeque<usize>,
    slots: Vec<Slot>,
}

enum Slot {
    Free,
    /// The enqueue caller owns the BIO while preparing it outside the lock.
    Preparing,
    /// The driver has accepted the BIO. The index remains in the FIFO.
    Ready(SubmittedBio, BlockRequest),
    /// The worker has taken the request for synchronization or submission.
    Pending(SubmittedBio),
    /// The worker owns the BIO during final copy-back or local failure.
    Completing,
}
```

Under the lock, reserve a free index and append it to `order` together.
A preparing head blocks later submissions. Under the same lock, publish `Ready` only while accepting.
On failure unlink the reservation and free its slot.
Wake the worker after either change. Removal closes `accepting` and lets preparing callers roll back.

For the ready head, install `Pending` before [submission](../vostd/device-and-queue.md#submission-and-completion). Keep its index at the head during the call.
On `WouldBlock` restore `Ready` with the returned request at the same position. No completion follows that rejection.
On acceptance unlink the index and keep `Pending` until the worker pops the result.
On permanent rejection or synchronization failure unlink the index and finish locally.
If removal wins before submission, fail the unsubmitted BIO locally.
During removal the worker also fails any remaining `Ready` entries, even behind a preparing head.

Move the BIO out once and mark the slot `Completing` before copying back.
Hold no FIFO lock across synchronization, submission, copying or `SubmittedBio::complete`.
Return the slot to `Free` after its last buffer access and before invoking the potentially reentrant completion callback.

**Draining.** A single sleepable worker submits ready heads and pops results.
This also serializes early completions with the return from `try_submit`.
Use [`sync_to_device`](../vostd/dma.md#synchronization-and-byte-access) before
submitting writes and `sync_from_device` before reading staged results.
After a successful read reply, synchronize and copy into the original BIO before reporting `BioStatus::Complete`.
Synchronization errors, failed replies, copy failures and permanent submission errors produce `BioStatus::IoError`.
Never overwrite a live slot on duplicate tag. Never block the worker on capacity.
Drain available results before sleeping and retry the head on `CAPACITY_AVAILABLE`.

On removal unregister outside the lock. Let an in-progress
`try_submit` resolve ownership before choosing local failure or queue draining.
Keep the worker and IRQ alive until all accepted tags retire. Drain and
[rearm](../vostd/device-and-queue.md#interrupt-delivery) before sleeping.

## Backend

Trusted setup binds one backend to the validated target and ordering domain
through [`Registry::attach`](../framework/backend-api.md#registration-and-identity).
These are proposed implementations of the framework callbacks.

```rust
/// Owns the target and the sequencer for this writable extent.
struct BlockBackend { /* private */ }

impl Backend<BlockProtocol> for BlockBackend {
    /// On the host worker, enqueue the owned request in dispatch order.
    /// Check stop_reason after insertion. Detach stopped work under the
    /// sequencer lock and finish it outside. Never wait for disk completion.
    fn handle(&self, request: HostRequest<BlockProtocol>);

    /// Sweep stopped work even behind a flush. On removal stop dispatch
    /// to the target. Leave issued work with its observer until retirement.
    /// Resume eligible work after releasing the sequencer lock.
    fn maintain(&self, removed: bool);
}
```

### Sequencer state

```rust
/// One ordering domain, protected by the sequencer lock.
struct SequencerState {
    waiting: VecDeque<HostRequest<BlockProtocol>>,
    outstanding_writes: usize,
    flush_running: bool,
    removed: bool,
}
```

Removal sets `removed` under the sequencer lock and prevents further selections.
One drain worker selects the head under the lock. A running flush blocks all later dispatch.
A flush at the head waits for zero outstanding writes. Before unlinking the head, count a write or mark the flush running.
Drop the lock before `submit`. Reads take neither charge.
The observer releases the matching charge, if any, under the same lock and schedules another drain.
On rejection the sequencer finishes the returned request and invokes the observer itself.
On acceptance only the adapter invokes it, possibly before `submit` returns.

Dispatch [accepted requests](../framework/backend-api.md#dispatch-and-completion) through the sequencer.
Validate the extent at attachment and recheck the relative range in the adapter.
For B bytes require `sector <= capacity` and `B / 512 <= capacity - sector` before adding the base.
Use checked arithmetic for every conversion.
A raw unnegotiated Flush is rejected with `UnsupportedFeature`.

Use the framework's [bounded buffer access](../framework/backend-api.md#host-buffer-access)
for copies between staging buffers and Linux pages.
For a split request, protect the first error and remaining reference count with the parent lock.
Start with one submitter reference, add one before each child handoff and release the submitter after construction stops.
Only the transition to zero queues final work. For a live read, copy back only if all children succeeded. Release access guards and record the result before notifying the observer.

```rust
/// Trusted adapter for submitting block operations to Linux.
/// Validates sector ranges and constructs Linux BIOs.
pub struct BlockTarget { /* private */ }

/// One preallocated observer per sequencer entry. The adapter holds a
/// reference until all children, copies and access guards have retired.
pub trait BlockCompletion: Send + Sync {
    /// Called once after recording the terminal status, by the adapter's
    /// final worker on acceptance or the sequencer on rejection.
    /// Hold no framework or sequencer lock on entry.
    /// Release the write count or barrier and schedule another drain.
    fn retired(&self);
}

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
    /// Ok transfers completion to the adapter. Arm observer before the
    /// call because retired can race its return. Err starts no access and
    /// never calls retired. The sequencer finishes the returned request
    /// and performs the same accounting locally. Preserve Cancelled and
    /// Removed, map QuotaExceeded to Framework(NoResources) and report
    /// remaining target validation failures as BlockStatus::IoError.
    ///
    /// # Context
    /// Non-sleeping. Reserve the handoff record and check the stop claim
    /// under the queue lock. A worker allocates bounce pages and submits
    /// BIOs. After handoff, allocation failure completes the request with
    /// Framework(NoResources). A partial submission must drain all children
    /// before reporting failure and notifying the observer.
    pub fn submit(
        &self,
        request: HostRequest<BlockProtocol>,
        observer: Arc<dyn BlockCompletion>,
    ) -> Result<(), Rejected<BlockProtocol>>;
}
```
