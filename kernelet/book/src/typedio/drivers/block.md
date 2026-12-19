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

Record the original `SubmittedBio` by tag before [submission](../vostd/device-and-queue.md#submission-and-completion).
For a successful read, synchronize for CPU access and copy the staged data back before reporting success.
Release the pending table lock before calling `SubmittedBio::complete` because
the callback can run synchronously.

## Backend

Dispatch [accepted requests](../framework/backend-api.md#dispatch-and-completion) through the sequencer.
Validate the extent at attachment and recheck the relative range in the adapter.
For B bytes require `sector <= capacity` and `B / 512 <= capacity - sector` before adding the base.
Use checked arithmetic for every conversion.
A raw unnegotiated Flush is rejected with `UnsupportedFeature`.

Use the framework's [bounded buffer access](../framework/backend-api.md#host-buffer-access)
for copies between staging buffers and Linux pages.
See the [sequencer](../../design/proposals/2026-12-18-typed-io-block.md#the-host-sequencer)
for the ownership change at target handoff.

```rust
/// Trusted adapter for submitting block operations to Linux.
/// Validates sector ranges and constructs Linux BIOs.
pub struct BlockTarget { /* private */ }

/// One preallocated observer per sequencer entry. The adapter holds a
/// reference until all children, copies and access guards have retired.
pub trait BlockCompletion: Send + Sync {
    /// Called once from a final worker after recording the terminal status,
    /// outside framework locks and independently of frontend delivery.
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
