# 2026-12-18 TypedIO Block

- Status: Draft
- Author(s): Irissssaa611
- Discussion: BIO ownership, write ordering and the cost of staging.
- Affected chapters: [TypedIO](2026-11-08-typed-io-review.md), [vOSTD](../what-vostd-adds-on-top.md) and [stopping a kernelet](../stopping-a-kernelet.md)
- Implementation or experiments: We reviewed the block I/O path and checked all six orders in which two writes and a flush could finish preparation. See [validation](#validation-and-evidence). Kernel tests and performance measurements are still pending.

> This page preserves the design as proposed for review. See [TypedIO](../../typedio/README.md) for the current implementation and interfaces.

## Summary

TypedIO Block would let an Asterinas filesystem inside a kernelet use a range of sectors on a Linux disk.
The filesystem can keep its existing read, write and flush operations.
A new driver in the kernelet would send them to a service on the Linux host through a [TypedIO queue](2026-11-08-typed-io-review.md).

For writes, the proposed driver captures the bytes while the caller still protects the source pages.
A flush must reach the disk after the writes it promises to persist.
We propose to copy data through a bounded pool of buffers and preserve submission order at both ends of the queue.
The cost is two copies per transfer and memory reserved for outstanding requests.

## A 4 KiB read

Suppose an application reads a page of a file for the first time.
The filesystem knows which disk blocks contain the data.
It asks the block layer to fill a page in memory.
Asterinas calls this operation, together with its destination buffers, a *block I/O request* (BIO).

The kernelet driver is the **frontend**.
The Linux service is the **backend**.
The host gives the frontend access to a particular disk range when the kernelet starts.
The driver presents that range as a disk starting at sector zero.

| Step | What happens to the read |
|---|---|
| 1. The filesystem submits the BIO. | The frontend keeps the original BIO and reserves a reusable 4 KiB destination that the host can write. |
| 2. The frontend submits a [read request](../../typedio-api/protocols/block.md#operations-and-results). | The queue carries a sector number and a description of the destination. A short identifier called a *tag* lets the driver find the BIO when the result arrives. |
| 3. The Linux adapter reads the disk. | It validates the range, adds the authorized base sector and reads into a private Linux page. After the read succeeds, it copies the data into the shared staging buffer. A failed copy makes the request fail. |
| 4. The frontend takes the completion. | It finds the original BIO by tag. If `BlockReply.status` is `BlockStatus::Success`, it calls `sync_from_device` and copies the bytes into the filesystem page. Only after both steps succeed does it complete the BIO with `BioStatus::Complete`. |

The queue carries descriptions and results. The 4 KiB travel through memory.

```text
Disk → private Linux page ──copy──▶ shared staging buffer ──copy──▶ filesystem page
```

**Why pay for both copies?** The two copies solve different problems.
The Linux storage stack may inspect or modify a page while processing it.
Giving it a private page lets it do so without racing a kernelet that can still change shared bytes.

On the frontend side, Asterinas lends the driver a slice of a buffer through `BioSegment::dma_slice()`.
Several requests can use different slices of the same allocation.
A reference to the allocation alone does not prevent the pool from reusing a particular slice.
The driver reserves a *staging buffer* in a preallocated pool and keeps that slot until host access and any frontend copy-back have ended.
Removing this copy requires a way to reserve the exact original slice.
Removing the Linux copy also requires checking every storage layer that can access the shared page.

## What the current kernel requires

**Removal during enqueue.** In `kernel/core/comps/block/src/bio.rs`,
`Bio::submit` restores the status from `Submit` to `Init` when `enqueue`
returns an error. Completing the same BIO during removal would race that
rollback. Removing the disk from the registry alone cannot prevent it because
a caller may already hold a reference.

The [frontend](../../typedio-api/drivers/block.md#frontend) reserves a local FIFO position under the FIFO lock and prepares the BIO outside that lock.
The [FIFO](../../typedio-api/drivers/block.md#fifo-and-completion-state) stores indices into a preallocated slot table.
A reservation establishes order. The driver accepts the BIO only when it publishes the prepared entry under the same lock that removal uses to stop admission.

- If removal closes admission first, the preparing caller skips its FIFO position, releases its staging slot and returns `BioEnqueueError::Refused` without calling `complete`.
- If the frontend publishes first, `enqueue` returns `Ok(())`. The driver must call `SubmittedBio::complete` exactly once, even if removal prevents submission to the host.

**When can the page cache use a read result?** A single Asterinas BIO can cover several pages.
The frontend submits one TypedIO request for that BIO. Linux may split it into several operations.
If page one succeeds and page two fails, the frontend completes the whole BIO with `BioStatus::IoError`.
The page cache uses one status for every page in the BIO, so neither page becomes up to date.
Even if all Linux reads succeed, both the host copy into staging and the frontend synchronization and copy-back must succeed before the frontend reports `BioStatus::Complete`.

> **Page cache.** The kernel keeps file contents in memory. A modified page is *dirty*. Sending its contents to disk is called *writeback*. An application can modify the same page again while writeback is in progress.

For a write, the critical decision is **when to take the copy**.
Suppose a page contains A when the filesystem submits it.
After the driver accepts the BIO, the page cache can release the page lock and an application can replace A with B.
The page cache marks the page dirty again for a later writeback.
That tracks the new change, but a worker that first reads the original page after the change could send B for the earlier request.

To capture A, the frontend copies the bytes into its reserved staging slot before publishing the local FIFO entry and returning `Ok(())` from `BlockDevice::enqueue`.
The caller must exclude concurrent writes during the copy. The driver holds no queue lock while copying.
This lets the page cache release the page lock after submission instead of waiting for the disk.
Larger copies hold the page lock longer and require more memory per queued request.
The [driver’s transfer limit](../../typedio-api/drivers/block.md#frontend) bounds both costs.
For example, 16 slots of 512 KiB each reserve 8 MiB before counting metadata or Linux private pages.

**Who reports a failure?** If preparation fails before local acceptance, `enqueue` returns an error.
The page cache guard restores the dirty state and clears the writeback flag for that submission.
After acceptance, the completion callback clears the writeback flag and leaves any newer dirty state intact.
The worker takes the BIO out of its slot and drops the FIFO lock before calling `SubmittedBio::complete` because the callback can run inline.

| Handoff | If the call returns `Err` | If the call returns `Ok` |
|---|---|---|
| Block layer → frontend · `BlockDevice::enqueue` | The frontend undoes any reservation. The caller rolls back the BIO without a completion callback. | The frontend owes one BIO completion, including on a later host rejection. |
| Frontend → framework · `Queue::try_submit` | The framework returns the request without a completion. The frontend retries `WouldBlock` at the FIFO head and completes a permanently rejected BIO with `IoError`. | The framework returns a `RequestId`. The frontend tracks the BIO by a tag installed before submission, since the result may arrive before the call returns. |
| Sequencer → Linux adapter · `BlockTarget::submit` | The sequencer finishes the returned request and releases its own write count or flush barrier. | The adapter owns the request until all child operations and copies end. Only the adapter calls `retired()` for this handoff. |

## From acceptance to persistence

> **Disk flush.** A disk can acknowledge a write while its data is still in a volatile cache. A successful [flush](https://docs.kernel.org/6.12/block/writeback_cache_control.html) makes earlier successful writes persistent within the device's guarantees.

Consider a filesystem that writes a transaction log (W1), asks for a flush (F), then writes a marker saying the transaction is committed (W2).
If the marker reaches storage before the log, a crash can leave a committed transaction with no recoverable contents.

Two independent races matter here.
First, W1 may still be copying when another worker prepares F.
If F looks only at writes already running on the disk, it sees zero and can pass W1.
Second, even if Linux receives W1 first, the adapter may still be submitting pieces of W1 when F arrives.

**Preserve order before dispatch.** Each call to `enqueue` reserves a FIFO position before preparing the BIO. Even F needs a position, although it carries no data.
A [single frontend worker](../../typedio-api/drivers/block.md#frontend) submits ready heads and drains completions.
The worker uses the slot index as the tag, so an out-of-order result identifies the original BIO directly.
On `WouldBlock` the framework returns the request. The worker puts it back with its BIO at the same FIFO position and drains other results to free capacity.
Blocking that worker until a slot becomes available could prevent it from freeing the very slot it needs.

On the host, the [ordered dispatch queue](2026-11-08-typed-io-review.md#request-submission-and-completion) assigns a position when the framework accepts a request, before scheduling worker preparation.
The dispatcher skips canceled entries in order. The framework keeps their slots charged until outstanding preparation references drain.
A request rejected by `try_submit` never enters the host dispatch order.

### The host sequencer

**Preserve order through completion.** The *sequencer* is the part of the backend that decides which requests may reach Linux.
If two queues could write the same sectors independently, one could issue a flush while the other still held an earlier write.
The first version therefore gives each disk range one queue and excludes overlapping writable attachments.
The [sequencer lock](../../typedio-api/drivers/block.md#sequencer-state) protects the waiting queue, outstanding write count and running flush.
Writes may run concurrently. The sequencer counts W1 before removing it from the queue so that F cannot reach the head with W1 unaccounted for.
F waits for the count to reach zero and blocks later dispatch until it retires.

| What happens | What the sequencer can do |
|---|---|
| W2 and F finish preparation before W1. | Nothing yet. The host queue still has W1 at its head. |
| W1 finishes preparation on the host. | The framework dispatches W1, F and W2 in order. The sequencer counts W1 before handing it to the adapter and holds F and W2. |
| The adapter records W1's final status after submission has ended and all children and accesses have finished. | The adapter calls `retired()`. The sequencer decrements the outstanding write count and issues F when it reaches zero, even if the frontend has yet to pop W1's result. |
| The adapter records the device's result for F and calls `retired()`. | The sequencer releases W2. A failed F also releases the barrier but provides no persistence guarantee. |

The sequencer must learn that W1 finished even if the kernelet exits.
It supplies a [completion observer](../../typedio-api/drivers/block.md#backend), a host callback that releases the count or the running flush.
The adapter can finish before its submission call returns.
The following Rust pseudocode shows why the count must already include the write.

```rust
let observer = sequencer.begin_write(); // Count W1 under the lock, then unlock.
if let Err(rejected) = target.submit(request, observer.clone()) {
    finish_rejected(rejected);
    observer.retired(); // No adapter callback follows a rejection.
}
```

If `BlockTarget::submit` accepts the request, only the adapter calls `retired()`, even if a Linux operation subsequently fails.
If it returns `Err`, no adapter callback follows. The sequencer resolves the returned request and invokes the observer itself.
Each `retired()` call schedules another pass over the queue.
The sequencer marks F as running under its lock, then drops the lock before calling the adapter.
Reads may finish independently once dispatched.
If cancellation prevents F from reaching the device, F provides no persistence guarantee.
If F has already reached the device, the sequencer holds later operations until the adapter records the device response and retires F.

W1 can fail even if F later succeeds. A flush cannot reconstruct missing data.
The driver must preserve each write's error.
The current page cache logs failed writeback but still lacks a way to reliably return that error on a later filesystem sync.
This limits the guarantee we can offer applications.

## Linux submission and teardown

A Linux BIO is a separate host operation.
If a request exceeds Linux device limits, the adapter splits it into several such operations, called *children*.
The original request is their *parent*.
The parent owns all shared memory references until the last access ends.

**When is the last child really finished?** Linux can report an early error inside [submission](https://github.com/torvalds/linux/blob/v6.12/block/blk-core.c).
If child one finishes before child two exists, counting only active children could free the parent underneath the submitter.
Count the submitter as one additional user of the parent.
In this Rust pseudocode each release schedules final work only if it reduced the count to zero.

```rust
let parent = Parent::new(request); // One reference for the submitter.
for range in ranges {
    let child = match build_child(range) {
        Ok(child) => child,
        Err(err) => { parent.record_error(err); break; }
    };
    parent.retain();
    submit(child, parent.on_child_end()); // Callback records status and releases one.
}
parent.release(); // No more children can be added.
```

If construction of child three fails, the submitter records the error and releases only unsubmitted resources.
Children one and two may still be using memory. The last release, including the submitter's own, schedules one final worker.
For a live read whose children all succeeded, the worker copies the data into the authorized destination and records any copy error.
It releases the access guards, records the final result and calls `retired()` once. A failed write may already have changed some sectors.

**What if the device is removed?** The frontend closes local admission and fails accepted BIOs that never reached the host.
For a concurrent `try_submit`, the frontend uses the return value to decide whether to finish the BIO locally or drain a framework completion.
On the host, `Backend::maintain` removes stopped, unissued work even behind a waiting flush.
Removal claims a request's result only if no other terminal outcome has won.
For issued work the adapter retains the pages until device access and any active copies end.
It skips a pending read copy for a discarded request.

A live frontend drains all accepted tags before unbinding its interrupt handler.
If the kernelet exits, the host discards undelivered results and releases its references after the last access ends.
A timeout alone gives no evidence that Linux has stopped using a page.

## Validation and evidence

For a queue initialized to W1, F, W2, mark the reserved positions ready in each of the six permutations. After each arrival remove only the longest ready prefix. All six produce W1, F, W2. This establishes the scheduling example under serialized list operations. The separate outstanding-write count is still required because dispatch order alone says nothing about device completion.

| Injected schedule | Observation required |
|---|---|
| Fail the local page mapping in one run. In another, permanently reject `try_submit` after `enqueue` succeeds. | Mapping failure restores dirty state without a BIO callback. Host rejection produces one local error completion whose callback clears writeback. |
| Read two pages, complete child two first and fail child one | Neither page is marked up to date. Both page locks become available. |
| Hold the first write in preparation, enqueue a flush and another write | The flush stays behind the first placeholder. Later writes stay off the device until flush completion. |
| Return `WouldBlock` for W1 with F behind it. Complete an older BIO and retry W1. | The old tag selects only the older BIO. W1 keeps its slot and reaches the host before F. No result is expected for the rejected submission. |
| Remove the disk just before and just after local publication | Before publication the caller rolls back with no callback. After publication exactly one completion arrives, even if host submission fails. |
| Finish child one inline and fail allocation for child two. | The submitter's reference keeps the parent alive until construction stops. The final worker reports one error and calls `retired()` once. |
| Remove the device during copy-back and repeat with forced client exit | No callback reaches a dead instance. A live client sees one terminal result after access ends. |
| Repeat a partition read at the final legal block and one block beyond | The first touches only the assigned range. The second reaches no Linux device. |

Compare native VirtIO, two-stage copies and a path that copies only on the host using the same backing extent, block sizes, outstanding depth and cache settings. Report copies and CPU time per operation alongside throughput, p95 latency and flush latency. For durability, write a numbered block, wait for flush, simulate power loss on a disposable test target and verify the last acknowledged generation. A throughput run cannot establish persistence.

## Open questions and decision

Pending review. Can the pool retain one slice independently of the BIO without exposing neighboring bytes? Does synchronous staging consume too much time under the page lock? Instrument lock hold time and rejected enqueues before adopting a direct path. Keep filesystem-level writeback error reporting as an explicit integration dependency for any end-to-end sync guarantee.
