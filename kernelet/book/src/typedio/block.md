# TypedIO Block

TypedIO Block connects Asterinas BIOs to a memory-backed test disk or a Linux file. A BIO is Asterinas’s block-I/O request, containing an operation, sector range, memory segments, and completion callback. The frontend implements `aster_block::BlockDevice`; the safe host backend validates requests and orders flushes. A trusted `BlockTarget` adapter performs Linux file I/O. These components are proposed work.

The holder supplies a regular-file or block-device descriptor through `KLET_ATTACH_DEVICE` before startup. The endovisor takes its own file reference and combines the file’s capabilities with the holder’s read-only restriction. The backend constructor stores the resulting immutable configuration for discovery and enforcement. Requests never supply a Linux device number or a file descriptor. This extends the attachment interface declared in `endovisor/uapi/endovisor.h` and handled in the endovisor’s sandbox code.

*Proposed protocol declarations. A `Sector` is an attachment-relative index in 512-byte units, independently of the target’s logical-block size. `MAX_SEGMENTS` is the wire-list bound; negotiated limits can be smaller.*

```rust
pub const MAX_SEGMENTS: usize = 32;

#[derive(Clone, Copy, Message)]
pub struct Sector(pub u64);

#[derive(Message)]
pub struct BlockConfig {
    pub capacity_sectors: u64,
    pub logical_block_size: u32,
    pub max_segments: u32,
    pub max_request_bytes: u64,
    pub read_only: bool,
    // Flush capability and target-specific restrictions must also be described.
}

#[derive(Message)]
pub enum BlockRequest {
    Read { sector: Sector, buffers: BoundedVec<KletBuf<Writable>, MAX_SEGMENTS> },
    Write { sector: Sector, buffers: BoundedVec<KletBuf<Readable>, MAX_SEGMENTS> },
    Flush,
}

#[derive(Message)]
pub struct BlockReply {
    pub status: BlockStatus,
}
```

`Writable` permits the host to fill read buffers; `Readable` permits the host to read write buffers. `BoundedVec` enforces only the compile-time bound of 32. Frontend preparation and host validation separately enforce `max_segments`, `max_request_bytes`, queue slot limits, and the maximum pages in each buffer. Capacity and byte-limit arithmetic must not overflow. The logical-block size must be nonzero and compatible with 512-byte addressing; the frontend and host check the target’s alignment requirements before starting I/O. Empty data requests need an explicit accept-or-reject rule; `Flush` carries no buffers.

`BlockStatus` must distinguish success, unsupported operation, invalid range, and I/O failure, and preserve no-space errors where the target reports them. The complete status enum, flush capability field, empty-request rule, and additional direct-I/O alignment restrictions remain [protocol details to settle](open-questions.md#block-configuration-and-target-contract). A failed read may have changed a prefix of its buffers; a failed write may have reached storage partially. Failure is not rollback.

A **flush** is an ordering barrier that asks the target to persist preceding successful writes before reporting success. The initial attachment has one submission queue. `Queue::try_submit` copies and validates the request in one host service call, records acceptance, and calls `Backend::handle` inline on the submitting carrier’s Linux stack. Handlers run in submission order per queue, with no framework lock held. The safe sequencer therefore receives the order directly; it does not reconstruct it from worker invocation order.

The frontend must preserve the order of successful `enqueue` calls through any staging worker. A flush cannot overtake an earlier staged write: that write must first be admitted or completed with an error. Host admission order then supplies the second ordering boundary. A replacement queue cannot open until the old queue and its outstanding work are quiescent, as required by [queue allocation](discovery-and-configuration.md). This prevents a new queue’s flush from bypassing old writes.

The sequencer tracks earlier writes still in flight, a waiting or active flush, and requests held behind it, within the attachment’s request limit. Reads and writes may otherwise finish out of order; callers must await completion when one operation depends on another. A flush starts only after all preceding writes have ended at the host, including immediate failures. Later writes remain held until that flush ends. Frontend consumption of replies is irrelevant to this test.

A failed flush still ends its barrier and reports failure; it cannot leave later requests permanently blocked. Cancellation of unstarted work can terminate it without I/O, but cancellation of submitted I/O cannot release buffers or advance the barrier before host access ends. `is_cancelled` makes the cancellation mark visible to the sequencer. Whether flush also reports earlier write failures, and how cancellation of the barrier itself is reported, remain [explicit decisions](open-questions.md#block-configuration-and-target-contract).

A conforming Block backend ends all host access and drops every buffer before finishing the request. The adapter enforces this order on its own success and error paths. Thus a normal `BlockReply` proves host quiescence, although image-side return processing may still be pending. The common framework does not enforce this policy for arbitrary split requests: dropping a separated completer can publish `BackendDropped` while another owner retains buffers. That limitation and possible framework enforcement remain in [Observing or demanding buffer return](open-questions.md#observing-or-demanding-buffer-return).

Unsupported durability must not silently become successful flush. A target with no volatile cache can legitimately complete a flush without sending a cache command. The memory-backed disk is a functional test device and provides no power-loss durability; its flush behavior must be identified as such in tests.

## Frontend integration

The current API in `../kernel/core/comps/block/src/bio.rs` is `BlockDevice::enqueue(SubmittedBio)`. Each `BioSegment::dma_slice()` returns `&Slice<DmaBuffer<FromAndToDevice>>`. `DmaBuffer` has `Direct`, `Pooled`, and `Arena` variants. The frontend must export a retained range from each variant without copying payload bytes.

This needs a real DMA implementation in vOSTD first. The current `vostd/src/mm/dma.rs` cannot construct a stream. The proposed implementation mirrors OSTD’s `DmaStream<D>` and `DmaCoherent` over a `USegment`, a reference-counted segment of untyped frames. Allocation, mapping, reader/writer, address, and size APIs remain compatible with OSTD. Synchronization performs no hardware DMA operation in this profile: host access is to ordinary grant pages. Existing callers passing `false` for cache coherence must work without inventing noncoherent hardware. A returned DMA address denotes sandbox storage, not a Linux physical or device address.

`KletBuf::new` borrows a stream and clones its frame references for the selected range. Submission retains another segment clone in the image slot. For `Direct`, the slice offset is relative to that stream. For `Pooled`, the existing `DmaSegment::storage()` exposes a segment slice; the BIO slice offset must be added to that slice’s offset. For `Arena`, the arena’s page-range offset must be added before the BIO slice offset. `DmaArena` currently exposes neither its backing stream nor a retained frame range. A safe export hook is therefore required; its exact API is [not yet specified](open-questions.md#dma-range-export).

Retaining frames prevents retyping or freeing those frames. It does not reserve a pool suballocation. The driver separately keeps the complete `SubmittedBio`, including its segments, until completion so normal pool reuse cannot race I/O. If a faulty frontend drops the BIO early, frame references still protect memory lifetime; they do not preserve the contents of its reused pool range.

The frontend adds `sid_offset()` to the starting sector from `sid_range()` with checked arithmetic. This incorporates partition translation exactly once. The result is relative to the attached file or device. The holder API does not yet define arbitrary sub-file extents, so the frontend must not assume an additional host base offset.

A bounded pending table stores the BIO before the host can complete inline. On synchronous rejection, the frontend removes the provisional entry and returns `BioEnqueueError`: capacity exhaustion maps to `IsFull`, an oversized request to `TooBig`, and an unsupported or invalid request to `Refused`. The current `Bio::submit` then resets its status metadata; the consumed BIO is not returned. Once `enqueue` succeeds, every later failure must call `SubmittedBio::complete` exactly once.

The [queue worker](interrupts.md#draining-and-re-enabling-notifications) removes a completed BIO under the pending-table lock, releases that lock, performs the required DMA synchronization, and calls `complete`. Success maps to `BioStatus::Complete`, unsupported operation to `NotSupported`, no space to `NoSpace`, and other final failures to `IoError`. A synchronization failure must become an error, not a successful read. Current `complete` runs inline at task level and defers through the block softirq at interrupt levels; driver locks must not span that call.

`BlockDeviceMeta` currently exposes only sector capacity and maximum segment count. The frontend must retain the rest of `BlockConfig` and enforce it itself. Unsupported alignment, size, or read-only requests cannot be passed through unchecked merely because the generic metadata cannot express the restriction. The initial reject-versus-split policy and supported target profile remain [open](open-questions.md#block-configuration-and-target-contract).

Current page-cache writeback in `../kernel/core/src/vm/page_cache/mod.rs` submits the cache page itself and tracks writeback through page state and completion callbacks. TypedIO preserves that ownership protocol; it does not assume an existing snapshot copy. Device discovery and registration must occur before the kernel tries to find or mount the disk, using the name and device identity expected by boot configuration.

## Safe host submission

<div class="background">

**Linux: file I/O iterators.** A `struct file` retains an opened Linux object and its operations. A `bio_vec` describes a page, offset, and length; an `ITER_BVEC` iterator presents a list of those ranges to `read_iter` or `write_iter`. A `kiocb` carries the file operation’s position, flags, and completion callback. An asynchronous operation can return `-EIOCBQUEUED` and complete later; other returns report the immediate byte count or error. Direct I/O requests bypass the normal file-cache data path where the target supports it.

</div>

`BlockTarget` holds the endovisor’s file reference. Its safe `read` and `write` methods consume the bounded list of buffers and a one-shot `done(BlockStatus)` callback; `flush` takes only that callback. Each call owns its completion obligation, including immediate validation or allocation failure. `done` may run in interrupt context and must neither allocate nor sleep.

At acceptance the framework validates every buffer’s checked range against the grant’s data pages, excluding metadata, holes, assignment-in-progress entries, and reclaiming entries. It acquires a Linux page reference for every covered page while excluding reclaim and teardown, and stores those pointers in the buffer slot. The existing `klet_grant_data_page` lookup alone does not acquire a reference. The required synchronization must be added to the current atomic reclaim protocol in `endovisor/balloon.c`.

The adapter obtains the retained pages through a sealed trusted accessor. It walks each lease in byte order, starting at its first-page offset, and emits `(page, offset, length)` entries that cover exactly the requested bytes. A segment may require several entries, and consecutive sandbox addresses need not have consecutive host physical pages. The adapter checks total vector count, byte count, file-position conversion, and target alignment before issuing I/O. It never re-resolves a grant address after acceptance.

The adapter builds an `ITER_BVEC` iterator over those entries and a `kiocb` for the retained file, then calls its `read_iter` or `write_iter`. For a file opened with `O_DIRECT`, it sets `IOCB_DIRECT` and uses asynchronous direct I/O where supported. If the target cannot perform asynchronous direct I/O, a framework worker performs the call. Flush always uses `vfs_fsync` on a worker. The design uses the file interface for both regular files and block devices; Linux performs any lower-level BIO construction and splitting.

The inline handler may take sleeping locks and start asynchronous I/O, but must not wait for I/O completion, the frontend, or another request. It hands blocking work to `typed_io::host::defer`, whose work-item allocation can fail. No framework or sequencer lock spans file submission, payload access, a callback, or a wait. The adapter must classify blocking paths before executing them on the carrier.

All callback-reachable state must be initialized and retained before invoking the file operation. The immediate-return and asynchronous-completion paths converge on exactly one finalization. Inline completion must not free state still used by the submitter. Short I/O must become an error unless the adapter explicitly completes the remaining range while preserving the original ownership; the initial short-I/O policy is still to be fixed. Allocation failure must not strand accepted work or require an unreserved allocation merely to publish its failure.

After file I/O and every follow-up access end, the adapter drops the buffers, publishing their return records, and invokes `done(status)`. Host buffer drop, completion publication, and any sequencer update reached by `done` use interrupt-safe synchronization. Starting a blocking flush from that callback requires a worker handoff; it cannot call `vfs_fsync` there. The allocation-free continuation and final file/vector cleanup rules remain [adapter obligations](open-questions.md#block-configuration-and-target-contract).

The host retains only the leased pages, file, outstanding-operation records, and module/instance references needed for completion. Grant mappings and metadata can disappear after death; CPU byte access uses retained pages through host mappings, never the old grant address. Teardown detaches notification and acceptance without waiting for I/O to finish. Module unload must remain blocked while callbacks or records are live.

Direct-I/O flags do not prove that every filesystem or stacked target avoids incompatible CPU access to shared bytes. Likewise, worker execution changes context, not byte-access safety. The common [cross-kernel access contract](open-questions.md#cross-kernel-byte-access) and target eligibility audit are prerequisites for supporting a target. This design does not yet specify a bounce-buffer fallback; adding one would require initialized storage, valid read-copy extents, copy-back completion ordering, and separate accounting.
