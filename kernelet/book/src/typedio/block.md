# TypedIO Block

<div class="background">

**Linux: BIO submission and completion.** Linux’s separate block-I/O object (`bio`) describes a block operation with page ranges and an end-I/O callback, `bi_end_io`. A request submitted through `submit_bio` may complete asynchronously or even before that function returns. See the [Linux 6.12 block API](https://docs.kernel.org/6.12/core-api/kernel-api.html) and [submission implementation](https://elixir.bootlin.com/linux/v6.12/source/block/blk-core.c).

</div>

The block protocol uses distinct read and write variants so the required host access is visible in the buffer types: a read carries `KletBuf<Writable>` values and a write carries `KletBuf<Readable>` values. Both are created from the bidirectional DMA buffers already held by Asterinas BIOs. The host attaches an authorized block-device range with fixed capacity, logical-block size, transfer limits, and read-only policy. Both frontend and backend validate alignment and reject arithmetic overflow; the host derives the real target from attachment authority, never from a request-supplied Linux device number.

A **flush** asks the device to make earlier writes survive a loss of power before reporting success. `BoundedVec<T, N>` below is the framework list whose length is bounded by both its compile-time maximum `N`, here the protocol constant `MAX_SEGMENTS`, and the negotiated segment limit. It dereferences to a slice of its elements, and `TryFrom` builds one from an array of at most `N` elements; the examples in these chapters use both.

*Proposed block protocol types.*

```rust
/// A block operation within an attached device's authorized sector range.
#[derive(Message)]
pub enum BlockRequest {
    /// Reads into buffers writable by the host.
    Read { sector: Sector, buffers: BoundedVec<KletBuf<Writable>, MAX_SEGMENTS> },
    /// Writes bytes readable by the host.
    Write { sector: Sector, buffers: BoundedVec<KletBuf<Readable>, MAX_SEGMENTS> },
    /// Persists preceding accepted writes before completing.
    Flush,
}

/// A final status. The backend returns the request's buffers before it replies.
#[derive(Message)]
pub struct BlockReply {
    pub status: BlockStatus,
}
```

The initial attachment has one ordered submission queue. At successful admission, the framework assigns the queue-local sequence in `RequestId` and records it before scheduling workers. The safe per-attachment sequencer follows that accepted order independently of handler invocation order. Each accepted entry reaches it as a request or a terminal record, so cancellation before dispatch leaves no gap; rejected submissions create no entry. This bookkeeping uses the already reserved request slots.

Data operations may complete out of order, but `Flush` waits for all earlier accepted writes and their final status, submits the underlying device flush, and completes only after that flush. Later writes are held until that ordering barrier completes.

A block backend returns every buffer of a request before it finishes the request. A frontend that sees a `BlockReply` then knows that host access to the request’s buffers has ended, which the completion of its BIO expects. The framework does not enforce this rule. `BlockTarget` implements it by dropping the buffers before it reports the status, and a backend that finishes a request without separating it obeys the rule by construction. A backend that broke the rule could corrupt the data of that kernelet’s I/O, but could not violate memory safety.

Unsupported flush is reported during negotiation and never silently treated as success. Failed or cancelled writes are not made successful by a later flush; their errors remain visible.

The frontend implements Asterinas’s existing [block interface](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/comps/block/src/lib.rs), `BlockDevice::enqueue(SubmittedBio)`. It obtains each segment’s `Slice<Arc<DmaStream>>` through `inner_dma_slice()` and lends the slice’s range with `KletBuf::new(slice.mem_obj(), slice.offset().clone())`; `BioSegment::new_from_segment` already accepts `USegment`. Page-cache callers keep using those objects.

*Proposed frontend sketch. `request_from_bio` checks ranges, creates a `KletBuf` for each segment, which clones the segment’s DMA `Arc`, and synchronizes write buffers before submission. `finish_bio` maps the completion result to BIO status and synchronizes successful read buffers before calling `SubmittedBio::complete`. The pending table is a bounded frontend structure; its helpers roll back ownership on rejection. The IRQ service loop calls `drain_completed`, then handles notification causes and rearms delivery as described above.*

```rust
fn enqueue(&self, bio: SubmittedBio) -> Result<(), BioEnqueueError> {
    let request = request_from_bio(&bio)?;
    // Publish local state before the host can complete, even on another vCPU.
    let tag = self.pending.insert(bio)?;
    match self.queue.try_submit(request, tag) {
        Ok(_id) => Ok(()),
        Err(error) => self.pending.reject(tag, error),
    }
}

fn drain_completed(&self) {
    while let Some(done) = self.queue.try_pop_completion() {
        let bio = self.pending.remove(done.tag);
        finish_bio(bio, done.result);
    }
}
```

BIOs already contain prepared DMA storage. Request construction uses bounded, preallocated metadata; any path needing new DMA storage or other sleeping preparation uses a bounded staging queue and an Asterinas worker.

The driver keeps `SubmittedBio` until retirement, including its `BioSegment` objects, so normal pooled-buffer reuse follows existing completion ownership. vOSTD’s pending references additionally retain the DMA owner if a buggy driver drops the BIO early. Holding the whole `DmaStream` does not prevent its safe pool from reusing a subrange; such reuse can corrupt this kernelet's I/O, but remains legal untyped access and cannot permit storage retyping.

Synchronous enqueue rejection drops owned segments and the closure, rolls back provisional buffer retention, and returns `BioEnqueueError`; `Bio::submit` resets its retained status metadata. The error does not return a BIO. Once enqueue succeeds, every later failure—including preparation or host rejection in a staging worker—calls `complete` exactly once.

The I/O path is application or filesystem → existing block/page-cache machinery → BIO segments → TypedIO block frontend → host backend → Linux BIO.

The inspected [page-cache backend](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/src/vm/page_cache/mod.rs) maps an existing cache page for reads, but copies a stable snapshot for writeback. TypedIO preserves that snapshot copy.

After enqueue succeeds, lower-level failure becomes a final BIO error after every segment is quiescent. No completion closure crosses the kernelet–host boundary; the frontend calls the original closure only while its kernelet instance is alive.

## Safe host submission

The [block backend example](backend-framework.md#example-a-block-backend) hands the buffers of each request to the adapter below. This is the ownership boundary between safe device code and the trusted Linux submission machinery.

*Proposed trusted adapter’s safe API.*

```rust
impl BlockTarget {
    /// Reads into `buffers`, starting at `sector` within the authorized range.
    /// Owns the buffers until all BIOs and any copy-back have ended, then
    /// drops them and calls `done` once, on a worker.
    pub fn read(
        &self,
        sector: Sector,
        buffers: BoundedVec<KletBuf<Writable>, MAX_SEGMENTS>,
        done: impl FnOnce(BlockStatus) + Send + 'static,
    );

    /// Writes the bytes of `buffers`, under the same ownership rule.
    pub fn write(
        &self,
        sector: Sector,
        buffers: BoundedVec<KletBuf<Readable>, MAX_SEGMENTS>,
        done: impl FnOnce(BlockStatus) + Send + 'static,
    );

    /// Flushes the device's write cache and calls `done` once, on a worker.
    pub fn flush(&self, done: impl FnOnce(BlockStatus) + Send + 'static);
}
```

Every call leads to exactly one call of `done`, including a call that the wrapper rejects before it starts any I/O, such as one outside the authorized range. By then the wrapper has dropped the buffers, so their return records precede the reply that `done` supplies.

The trusted wrapper reaches the retained pages behind the buffers through an interface that safe backends do not have, builds Linux BIOs from them, and moves the buffers into its record of outstanding I/O before calling `submit_bio`. It splits requests to respect device limits on separate memory ranges (*scatter/gather*), combines their final statuses, and defers cleanup that may sleep until execution leaves the interrupt handler.

The wrapper holds the buffers, the backing device, and module code until `bi_end_io` and all follow-up work are done; only then does it drop the buffers. Because a buffer cannot be returned while the wrapper owns it, neither abandoned frontend state nor safe backend code can free storage still owned by a submitted BIO. Allocation failures preserve the same ownership rules.

Direct submission is restricted to coherent, audited DMA paths that do not make incompatible CPU accesses to shared payload. The wrapper selects this mode from trusted target capabilities. For other Linux targets it copies through private bounce storage using the host byte-access adapter; read completion includes the final copy-back. A device mapping or successful Linux page reference alone does not establish that every layer of a storage target permits concurrent shared-byte access.

These wrappers are proposed work. Linux 6.12's [Rust block module](https://elixir.bootlin.com/linux/v6.12/source/rust/kernel/block.rs) exposes the multi-queue driver module `mq`, not the complete safe consumer-side submission and retained-shared-buffer interface above. Its [network module](https://elixir.bootlin.com/linux/v6.12/source/rust/kernel/net.rs) likewise does not supply this stream file adapter. Safe backends are feasible only after implementing and auditing the BIO, byte-access, file/poll, accounting, and work-lifetime wrappers; their code belongs in the TCB budget.
