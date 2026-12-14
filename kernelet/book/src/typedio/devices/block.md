# TypedIO Block

TypedIO Block provides read, write, and flush operations on an authorized
sector range of a Linux block device.
The frontend converts Asterinas BIOs into `BlockRequest` values;
the backend applies ordering policy and submits operations to the Linux
block layer through a trusted wrapper.

## Protocol types

```rust
pub enum BlockRequest {
    Read {
        sector: u64,
        buffers: BoundedVec<Slice<Arc<DmaStream>>>,
    },
    Write {
        sector: u64,
        buffers: BoundedVec<Slice<Arc<DmaStream>>>,
    },
    Flush,
}

pub struct BlockReply {
    pub status: BlockStatus,
}
```

Read and write variants both use `Slice<Arc<DmaStream>>` —
the same bidirectional DMA type already held by Asterinas BIO segments.
The operation variant determines the required host access direction
(read → host writes into buffer; write → host reads from buffer),
which the framework checks against the buffer's declared direction
during admission.

`BlockConfig` supplies the attachment's capacity, logical-block size
(the required transfer unit), transfer limits (maximum segments per
request, maximum bytes per segment), and read-only policy.
`BlockStatus` is the completion status of a block operation; its
specific variants are not yet determined.

## Sector validation

The host attaches an authorized block-device range with fixed capacity,
logical-block size, and transfer limits.
Both frontend and backend validate sector alignment and reject arithmetic
overflow.
The host derives the real target from attachment authority —
a request-supplied Linux device number is never used.

The attachment may be read-only.
A write request against a read-only attachment is rejected at admission.

## Sequencer ordering

The block backend uses a per-attachment **sequencer** that enforces
operation ordering without blocking the handler thread.

The sequencer receives accepted requests in the order the framework
admitted them.
Each request occupies a slot reserved at queue-open time, so cancelled
or rejected requests leave no gaps in the sequence.

**Read and write** operations may complete out of order —
the sequencer submits them to the `BlockTarget` as soon as they are ready.

**Flush** is an ordering barrier:
- It waits for all earlier accepted writes and their final statuses.
- It submits the underlying device flush.
- It completes only after that device flush finishes.
- Later writes are held until the flush barrier completes.

Unsupported flush is reported during negotiation.
A backend that does not support flush rejects `Flush` requests at admission,
never silently treating them as success.

Failed or cancelled writes are not made successful by a later flush —
their errors remain independently visible.

## Frontend integration

The block frontend implements Asterinas's existing `BlockDevice` trait,
converting `SubmittedBio` values into `BlockRequest` values:

1. Extract the sector, operation kind, and buffer segments from the BIO.
2. Create `Slice<Arc<DmaStream>>` values by cloning the BIO's existing
   DMA `Arc`s — no new allocation.
3. For writes, call `sync_to_device` on each buffer before submission.
4. Insert the BIO into a local pending table under a fresh tag.
5. Call `queue.try_submit(request, tag)`.

On completion, the IRQ worker:
1. Drains completions from the queue.
2. Looks up each tag in the pending table to recover the BIO.
3. For successful reads, calls `sync_from_device` on each buffer.
4. Calls `SubmittedBio::complete(status)`.

The frontend drops `SubmittedBio` only after completion —
normal pooled-buffer reuse follows existing completion ownership.
If a buggy driver drops the BIO early, the trusted pending table retains
the DMA owner until completion arrives.

## Safe host submission

The block backend hands accepted requests to a `BlockTarget`:

```rust
impl BlockTarget {
    pub fn submit(
        &self,
        request: HostRequest<host::BlockRequest>,
    ) -> Result<(), Rejected<host::BlockRequest>>;
}
```

This is the ownership boundary between safe backend code and the trusted
Linux wrapper.
On success, the wrapper has consumed the `HostRequest` —
the backend can no longer access its buffers.

The trusted wrapper:

1. Validates the sector and buffer ranges against the attachment.
2. Builds Linux `bio` structures from the retained DMA ranges.
3. Splits requests that exceed the device's per-operation limits
   (scatter/gather) and combines their final statuses.
4. Records ownership in an outstanding-I/O record and calls `submit_bio`.
5. Retains pages, the backing device, and module references until every
   `bio` callback has fired.
6. Publishes completion only after all BIOs and any copy-back have ended.

**Direct DMA.**
The wrapper can submit BIOs that reference the retained DMA pages directly
only when the entire data path — storage driver, block layer, I/O scheduler,
device driver — has been audited for compatibility with the opaque-copy
access model.
A successful Linux page reference alone does not establish this compatibility.

**Bounce buffers.**
For unaudited targets, the wrapper allocates private bounce pages, copies
write data in or read data out, and completes the copy-back before
retirement.
This preserves safety at the cost of an extra copy, charged to the
backend's performance budget.

## Flush and persistence

A successful `Flush` means that all writes accepted before it have been
persisted to the device — they will survive a power loss.
The flush itself is submitted as a Linux block-layer flush through the
same trusted wrapper.

The sequencer ensures that no write accepted after the flush can reach
the device before the flush completes.
This is a runtime ordering guarantee, not a memory barrier or cache
operation — the disk sees writes in the order the sequencer released them.

## What's next

The [interface specification](../interface-spec/README.md) gives the exact Rust
definitions for `BlockRequest`, `BlockReply`, `BlockConfig`, `BlockStatus`,
`BlockTarget`, and every other type described here.