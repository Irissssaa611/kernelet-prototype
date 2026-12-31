# TypedIO Block

TypedIO Block connects Asterinas BIOs to a memory-backed disk or a Linux file. A **BIO** is Asterinas’s block-I/O request, containing an operation, sector range, memory segments, and completion callback. The frontend in `asterinas/typedio/block.rs` implements `aster_block::BlockDevice`. The safe host backend validates requests and orders flushes; a trusted `BlockTarget` adapter performs Linux file I/O.

The sandbox’s holder attaches devices before startup with `KLET_ATTACH_DEVICE` and `struct klet_device`. `KLET_DEVICE_BLOCK` takes a regular-file or block-device descriptor in `fd`, with zero `reserved`. `KLET_DEVICE_RAMDISK` takes a byte size in `ramdisk_bytes` and `fd = -1`. `KLET_DEVICE_READONLY` restricts writes. The attachment set remains fixed after startup. The file adapter retains its own file reference and the holder’s attach-time credentials; requests never supply a Linux descriptor or device number.

*Unchanged from `typedio/protocols/src/block.rs`.*

```rust
#[derive(Clone, Copy, Message)]
pub struct BlockConfig {
    pub capacity_sectors: u64,
    /// Preferred target alignment; validity requires only 512-byte sector alignment.
    pub logical_block_size: u32,
    pub max_segments: u32,
    pub max_request_bytes: u32,
    pub read_only: bool,
    pub flush_supported: bool,
}
```

A `Sector` is an attachment-relative index in 512-byte units, independently of logical-block size. `BlockRequest::Read` carries `BoundedVec<KletBuf<Writable>, MAX_SEGMENTS>`; `Write` carries the corresponding `Readable` buffers; `Flush` carries none. `Writable` authorizes host writes into a read destination, and `Readable` authorizes host reads of write data. `MAX_SEGMENTS` is 32, and the current backends advertise at most 1 MiB per request. Queue slots and pages per buffer impose additional bounds.

The frontend rejects empty data BIOs, non-sector-aligned ranges, and access beyond capacity, and splits large BIOs into requests within the advertised byte, segment, and page-span limits. The backend validates those limits on each request. Offsets and lengths need only be multiples of 512 bytes; `logical_block_size` reports the target’s preferred alignment. Arithmetic is checked before I/O. `BlockStatus` distinguishes `Success`, `IoError`, `OutOfRange`, `Invalid`, `ReadOnly`, `Unsupported`, and `NoSpace`. A short file transfer is `IoError`; the adapter does not continue it. An error can follow partial changes to storage or read buffers, so failure does not imply rollback.

The file constructor retains a readable file implementing `read_iter`; writable attachments also require write permission and `write_iter`, reject append mode, and enforce block-device read-only state. It derives capacity once and rounds down to a 512-byte sector. Preferred alignment comes from a block device’s logical block size or a regular file’s filesystem block size (at least 512 bytes). Direct-I/O offset and memory constraints come separately from the block device or the filesystem’s `STATX_DIOALIGN` report. Unknown direct-I/O constraints select buffered I/O. `flush_supported` reflects the file’s `fsync` operation.

**Current limitation.** The attachment does not grant exclusive ownership of its backing file, freeze its size, or describe a sub-file extent. Truncation, removal, file-flag changes, or external writes can invalidate assumptions behind the immutable configuration. There is no live geometry update, bounce-buffer fallback, or general audit establishing that every accepted filesystem or stacked device supports the shared-byte access contract. [Block configuration and target contract](open-questions.md#block-configuration-and-target-contract) records these limits.

A **flush** is an ordering barrier that asks the target to persist preceding successful writes. Each block attachment permits one queue. The host invokes `Backend::handle` inline in admission order on the submitting carrier, with no framework lock held. A replacement queue cannot open until the closed queue is retired, so replacement cannot bypass its outstanding writes.

The frontend preserves accepted BIO order: a new BIO never overtakes an earlier accepted BIO, including one awaiting host admission. A flush therefore follows every write accepted before it. This is submission order, not completion order; independent reads and writes may complete out of order, and callers must await completion for dependent operations.

The host sequencer counts active writes and retains prepared requests behind a waiting or active flush. A flush starts after all preceding writes end. Later requests remain held until the flush ends; reads already in flight do not delay it. Preparation happens before sequencer admission, so allocation or validation failure cannot decrement a write count that was never incremented. Waiting entries are reserved at attachment creation, bounded by the single queue’s maximum 256 request credits.

A failed or cancelled flush still ends its barrier. Cancellation is checked before I/O starts; already submitted Linux I/O retains its buffers until completion. The flush reports its own result, without explicitly aggregating earlier write failures. Those writes retain their individual error results. A RAM-disk flush orders volatile memory copies but provides no power-loss durability. Readback and remount tests establish functionality, not persistence after loss of volatile state.

The adapter drops every buffer after host access ends and before publishing `BlockReply`, on success and failure paths. Thus an ordinary block reply proves host quiescence, even if image-side return records remain to be processed. The common framework does not enforce that policy for an arbitrary backend that separates a completer from its buffers; [Observing or demanding buffer return](open-questions.md#observing-or-demanding-buffer-return) retains that distinction.

## Frontend integration

Boot initialization discovers block attachments and registers them as `vda`, `vdb`, and so on, exposing the first as `/dev/vda`. Each disk opens a queue with depth 64, 256 buffer slots, and a limit of 256 pages per buffer. `BlockDeviceMeta` advertises sector capacity and segment count; the driver retains the rest of `BlockConfig` for validation. Misaligned BIOs are rejected. Larger BIOs are split into adjacent, ordered TypedIO requests, including when one segment exceeds the 256-page buffer limit or begins partway through a page. A shared completion owner retains the original BIO until all parts finish, completes it exactly once, and reports the first error. Later BIOs, including flushes, cannot overtake the remaining parts.

vOSTD’s DMA storage is implemented over `USegment`, a reference-counted segment of untyped grant frames. `DmaStream` and `DmaCoherent` preserve the APIs used by Asterinas. Their addresses denote sandbox storage, not Linux physical addresses. Streaming synchronization validates ranges but performs no hardware cache maintenance in this coherent host-access profile. Existing callers can pass either cache-coherence hint.

For each `BioSegment`, the driver takes `dma_slice()` and calls `DmaBuffer::retained_range` with the slice’s offset range. That export handles direct streams, pooled segments, and arenas: it adds the appropriate backing offset, checks the exact range, clones the covering frames, and returns the byte range relative to those frames. `KletBuf::from_owned_segment` consumes this retained range without copying payload bytes. The driver adds `sid_offset()` to the BIO’s starting sector exactly once for partition translation.

Frame references prevent freeing or retyping frames, but do not reserve a pool suballocation. Pending parts retain the complete `SubmittedBio`, including its segments, directly or through their shared completion owner until all parts finish. This prevents normal pool reuse while the host accesses the bytes. Writes synchronize their segments before submission; reads synchronize them before BIO completion. A synchronization failure becomes an I/O error.

`enqueue` first validates the BIO. In task context, with no staged BIO ahead, no active submitter, and a free pending entry, it reserves the submission head and enters TypedIO inline. Calls under an IRQ or preemption guard instead stage the BIO: `SUBMIT` may sleep in Linux even though it does not wait for I/O completion. Competing enqueues also append to staging while the head is being prepared or submitted. A Boolean submission reservation preserves this ordering without holding a spinlock across the host call.

The driver installs the pending BIO before `try_submit`, because an IRQ can complete it before that call returns. On temporary pressure, it removes the pending entry and restores the BIO at the front of staging. A capacity-change flag records an IRQ while the head was outside the state lock, closing the race where the IRQ saw no staged work to wake. Permanent preparation or transport failure completes the accepted BIO with an error.

**Current limitation.** The staging queue is unbounded, like Asterinas’s VirtIO block staging queue. BIO callers treat refusal as an I/O error rather than retryable pressure; the earlier bounded stage made `fsync` fail with `EBUSY`. The fixed pending table bounds host-admitted work, but does not bound memory retained by accepted, unsubmitted BIOs. A bounded stage needs a BIO-layer backpressure contract, recorded in [Block configuration and target contract](open-questions.md#block-configuration-and-target-contract).

The submission thread retries staged BIOs in order, with a budget of 64 per pass. It sleeps for capacity notifications when the queue is full. The IRQ callback separately drains up to 64 completions, removes their pending entries, and completes BIOs without holding the queue or pending-table lock. Asterinas defers the callbacks of a BIO that completes in interrupt context to its block softirq. After line delivery, the [first-level bottom half](../design/virtual-interrupts.md#nested-delivery) normally runs the block softirq immediately. A completion arriving during a softirq callback stays pending for a later round. `Success` maps to `BioStatus::Complete`, `Unsupported` to `NotSupported`, `NoSpace` to `NoSpace`, and other final errors to `IoError`.

After draining, the callback acknowledges causes and rearms atomically. More completions or returns cause a local IRQ continuation; newly available capacity wakes the submission thread. This removes the frontend’s own worker thread from eligible submissions and from completions. The per-vCPU softirq thread takes over if the round limit is reached or the scheduler requests a yield. [Performance results](performance-results.md) reports the measured block path and its comparison limits.

## Safe host submission

<div class="background">

**Linux: file I/O iterators.** A `struct file` retains an opened Linux object. A `bio_vec` describes a page, offset, and length; an `ITER_BVEC` iterator presents those ranges to `read_iter` or `write_iter`. A `kiocb` carries position, flags, and a completion callback. `-EIOCBQUEUED` transfers completion to that callback; other returns report an immediate count or error. `IOCB_DIRECT` requests direct I/O, while `IOCB_NOWAIT` asks the file path to return instead of waiting for an unavailable resource.

</div>

Host buffer acceptance pins currently backed grant data pages under the grant lock, excluding removal of the last grant reference. Metadata, holes, transitional entries, and excessive page counts are rejected. `BlockTarget` walks the retained page pointers, first-page offsets, and lengths into vectors that cover exactly the leased bytes. Adjacent sandbox addresses need not denote adjacent Linux pages. The adapter never resolves the old grant address again after acceptance.

`BlockTarget::read`, `write`, and `flush` prepare a `PreparedIo`: owned buffers, completion policy, file and credential references, a bounded vector array, and an embedded worker record. Preparation can fail before ownership reaches Linux; buffers are dropped before the backend publishes that failure. `PreparedIo::start` transfers the prepared operation to C. Reserving worker and cleanup records before submission allows completion callbacks to advance the sequencer without allocating or sleeping.

An eligible read or write starts directly on the submitting carrier with `IOCB_NOWAIT | IOCB_DIRECT`. Eligibility requires a file opened with `O_DIRECT`, Linux support for direct and NOWAIT I/O, request offset, length, and buffer memory satisfying the target’s direct-I/O alignment, and no known need for block-layer splitting. Other requests go to the worker; alignment failures use a `kiocb` without `IOCB_DIRECT`, even when the file was opened with `O_DIRECT`. For block devices, a request exceeding `queue_max_sectors` in bytes also goes to the worker, because Linux refuses splitting on its NOWAIT path. The adapter does not compare page-vector count with `queue_max_segments`; the NOWAIT attempt checks actual segment and boundary limits, and `-EAGAIN` triggers the retry described below. Linux’s file and block layers perform the actual splitting.

**Current limitation.** The adapter passes one vector entry per page, and Linux decides whether a NOWAIT request needs splitting by counting those entries. A request with more pages than the device accepts segments therefore always fails its inline attempt and runs again on the worker. In the direct-write benchmark, whose VirtIO disk has a 64-entry queue without indirect descriptors, the 1 MiB writes took that path: 260,157 of 326,239 writes in one run were retried, which matches the number of 1 MiB writes; the remaining writes were smaller. Joining physically adjacent pages into one entry, or sending such requests to the worker without the failed attempt, would remove the wasted attempt; neither has been tried.

The worker retries without `IOCB_NOWAIT`, retaining direct-I/O mode only when selected for that request. Flush always calls `vfs_fsync` there. A synchronous NOWAIT return of `-EAGAIN` or `-EOPNOTSUPP` is retried only when the iterator and position show no progress. An asynchronous NOWAIT completion of `-EAGAIN` also requests a worker retry. Partial synchronous I/O is final and becomes `IoError`, avoiding a replay of already transferred data.

The asynchronous retry needs a handoff because a completion callback can run before `read_iter` or `write_iter` returns. The request’s `inline_state` has three states:

| State | Ownership consequence |
|---|---|
| `TIO_BLOCK_SUBMITTING` | The submitter can still access the iterator and vectors |
| `TIO_BLOCK_RETURNED` | Submission returned; a callback can queue the retry itself |
| `TIO_BLOCK_RETRY` | An early callback requests that the submitter queue the retry after return |

The submitter holds an extra reference across the file call. The callback’s reference becomes the worker’s reference on retry. This prevents the worker from reinitializing an iterator still in use by the original submission and prevents early completion from freeing the request record beneath the submitter.

Regular-file writes also balance Linux filesystem-freeze write accounting. The inline path uses a nonblocking acquisition and defers if it cannot acquire it. Worker execution restores the holder’s credentials and retained memory-accounting scope. These scopes have their own references because completion may free the request before the worker restores its previous context.

Finalization drops the Rust buffer leases before invoking the safe backend’s `Completion::complete`. Every completion, including a read, advances the sequencer and starts newly eligible prepared work through its reserved worker records. File references, credentials, accounting references, and metadata outlive every callback that needs them; deferred frees retain module text until cleanup ends. Sandbox teardown disables notifications and discards grant mappings without waiting for this I/O. Outstanding operations continue through their retained pages and host records.

**Current limitation.** Page retention establishes lifetime, not compatibility of every possible host access with concurrent guest aliases. Neither direct I/O nor worker execution settles the [cross-kernel byte-access audit](open-questions.md#cross-kernel-byte-access). The implementation passes leased pages directly and has no copying fallback for targets that need a different access contract.

The block fixture enables `typedio.selftest` explicitly. It submits 512-byte I/O at a subpage buffer offset, verifies BIOs exceeding 1 MiB and 32 segments with one completion each, and follows split writes with a flush when supported. Its default file/device matrix includes a VirtIO disk advertising 4096-byte logical and physical blocks, so those sector-sized requests exercise the Linux adapter’s buffered worker path. The separate 384-write staging probe still checks atomic submission and SMP drain continuation.
