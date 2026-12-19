# 2026-12-18 TypedIO Block

- Status: Draft
- Author(s): Irissssaa611
- Discussion: BIO ownership, write ordering and the cost of staging.
- Affected chapters: [TypedIO](2026-11-08-typed-io.md), [vOSTD](../what-vostd-adds-on-top.md) and [stopping a kernelet](../stopping-a-kernelet.md)
- Implementation or experiments: We reviewed the block I/O path and checked all six orders in which two writes and a flush could finish preparation. See [validation](#validation-and-evidence). Kernel tests and performance measurements are still pending.

## Summary

TypedIO Block would let an Asterinas filesystem inside a kernelet use a range of sectors on a Linux disk.
The filesystem can keep its existing read, write and flush operations.
A new driver in the kernelet would send them to a service on the Linux host through a [TypedIO queue](2026-11-08-typed-io.md).

A write must capture the version of a page the filesystem submitted, even if the application changes it again.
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
| 2. The frontend submits a [read request](../../typedio/protocols/block.md#operations-and-results). | The queue carries a sector number and a description of the destination. A short identifier called a *tag* lets the driver find the BIO when the result arrives. |
| 3. Linux reads the disk. | The backend checks the range, adds the disk's starting sector and asks Linux to read into a private page. It copies the bytes into the shared destination before reporting success. |
| 4. The driver receives the result. | It finds the BIO by tag, makes the host's writes visible to the CPU and copies the bytes into the original page. Only then can the filesystem let the application read it. |

The queue carries descriptions and results. The 4 KiB travel through memory.

```text
Disk → private Linux page ──copy──▶ shared staging buffer ──copy──▶ filesystem page
```

**Why pay for both copies?** The two copies solve different problems.
The Linux storage stack may inspect or modify a page while processing it.
Giving it a private page lets it do so without racing a kernelet that can still change shared bytes.

On the frontend side, Asterinas lends the driver a slice of a buffer through `BioSegment::dma_slice()`.
Several requests can use different slices of the same allocation.
Keeping the allocation alive can still let the pool hand that slice to someone else.
The driver instead reserves a *staging buffer*, a slot in a preallocated pool that it controls until this operation finishes.
Removing this copy requires a way to reserve the exact original slice.
Removing the Linux copy also requires checking every storage layer that can access the shared page.

## What the current kernel requires

**Removal during enqueue.** In `kernel/core/comps/block/src/bio.rs`,
`Bio::submit` restores the status from `Submit` to `Init` when `enqueue`
returns an error. Completing the same BIO during removal would race that
rollback. Removing the disk from the registry alone cannot prevent it because
a caller may already hold a reference.

The [frontend](../../typedio/drivers/block.md#frontend) publishes a prepared
entry and closes admission under the same FIFO lock. If removal wins,
the preparing caller releases its slot and returns an enqueue error.
If publication wins, the driver owes a completion even if no host request
is ever sent. Only the short decision requires the lock. A slow copy cannot
hold up removal of unrelated entries.

So far the read involved a single page. A single request can also cover several pages.
If Linux fills page one and fails on page two, the driver has to decide whether the filesystem may use either page.
Asterinas gives all pages in this batch one success or failure result.
Reporting success early would let an application read stale data from page two.
We therefore keep one TypedIO request per original BIO and report success only when every part and the final copy have succeeded.

> **Page cache.** The kernel keeps file contents in memory. A modified page is *dirty*. Sending its contents to disk is called *writeback*. An application can modify the same page again while writeback is in progress.

For a write, the critical decision is **when to take the copy**.
Suppose a page contains A when the filesystem submits it.
After the driver accepts it, the filesystem can unlock the page and an application can replace A with B.
A worker that reads the page later might send B for the first write.

The frontend therefore reserves a place in submission order and copies A into its staging slot before returning success.
It uses preallocated memory and releases the queue lock during the copy.
The caller must exclude other writers while the copy runs.
Larger copies hold the page lock longer and require more memory per queued request.
The [driver’s transfer limit](../../typedio/drivers/block.md#frontend) bounds both costs.
For example, 16 slots of 512 KiB each reserve 8 MiB before counting metadata or Linux private pages.

**Who reports a failure?** If the copy fails before the driver accepts the BIO, the filesystem can mark the page dirty again.
Once the driver accepts it, the filesystem expects exactly one completion callback, even when the host later refuses the request. The callback tells the filesystem that the driver has finished using the BIO and reports the outcome.
Returning an error and invoking the callback would make two paths try to finish the same operation.
The callback can run inside `SubmittedBio::complete`, so the driver releases its pending table lock before calling it.

| Handoff | If rejected | If accepted |
|---|---|---|
| Filesystem to frontend | Return an enqueue error. Skip the reserved position and leave cleanup to the caller. | The frontend owes the caller one BIO completion. |
| Frontend to host queue | Keep the request at the head on temporary pressure. Fail the BIO on permanent rejection. | The host retains the shared range. The frontend keeps the original BIO until the result arrives. |
| Host to Linux adapter | The host still owns the request and must finish it. | The adapter owns completion through the last Linux operation and copy. |

## From acceptance to persistence

> **Disk flush.** A disk can acknowledge a write while its data is still in a volatile cache. A successful [flush](https://docs.kernel.org/6.12/block/writeback_cache_control.html) makes earlier successful writes persistent within the device's guarantees.

Consider a filesystem that writes a transaction log (W1), asks for a flush (F), then writes a marker saying the transaction is committed (W2).
If the marker reaches storage before the log, a crash can leave a committed transaction with no recoverable contents.

Two independent races matter here.
First, W1 may still be copying when another worker prepares F.
If F looks only at writes already running on the disk, it sees zero and can pass W1.
Second, even if Linux receives W1 first, the adapter may still be submitting pieces of W1 when F arrives.

**Preserve order before dispatch.** The frontend reserves a queue position before copying each write.
A single worker submits ready entries from the head, keeping the head in place when the host queue is full.
An independent completion worker must remain able to free space.
On the host, the [ordered dispatch queue](2026-11-08-typed-io.md#request-submission-and-completion) reserves a position at acceptance, before scheduling preparation.
Canceled entries are skipped in order and remain charged until preparation releases them.
A rejected request never enters that order.

### The host sequencer

**Preserve order through completion.** The *sequencer* is the part of the backend that decides which requests may reach Linux.
If two queues could write the same sectors independently, one could issue a flush while the other still held an earlier write.
The first version therefore gives each disk range one queue and excludes overlapping writable attachments.
The sequencer lets writes run concurrently until a flush reaches the head.
It counts outstanding writes and holds everything behind the flush until the disk returns its result.

| What happens | What the sequencer can do |
|---|---|
| W2 and F finish preparation before W1. | Nothing yet. The host queue still has W1 at its head. |
| W1 becomes ready. | Receive W1, F and W2 in order. Count W1 before handing it to the adapter. Keep F and W2 waiting. |
| The last piece of W1 finishes. | Record W1's status and reduce the count. Start F when it reaches zero, even if the frontend has yet to read W1's result. |
| F finishes. | Record its result before releasing W2. Failure allows the queue to progress but gives the filesystem no persistence guarantee. |

The sequencer must learn that W1 finished even if the kernelet exits.
It supplies a [completion observer](../../typedio/drivers/block.md#backend), a host callback that releases the count or the running flush.
The adapter can finish before its submission call returns.
The following Rust pseudocode shows why the count must already include the write.

```rust
let observer = sequencer.begin_write(); // Count W1 under the lock, then unlock.
if let Err(rejected) = target.submit(request, observer.clone()) {
    finish_rejected(rejected);
    observer.retired(); // No adapter callback follows a rejection.
}
```

On success only the adapter calls `retired()`.
Each call schedules another pass over the queue.
The worker marks a flush running before issuing it and holds no sequencer lock across a device call. Reads may finish independently once dispatched.
An unissued canceled flush loses its guarantee. Once issued, it holds later operations until the device responds.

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

If construction fails on child three, free only the unsubmitted pieces.
The first two may still be using memory.
The final worker copies successful reads into live destinations, releases access guards, records the first error or success and notifies the sequencer.
A failed write may already have changed some sectors.

**What if the client disappears?** Stop accepting new work, fail local requests that never reached the host and cancel unissued host work.
A maintenance pass removes stopped entries even behind a waiting flush.
For issued requests, removal claims the result only if another outcome has yet to win.
Skip a pending read copy for a discarded request, but let any copy already in progress finish.

A live frontend drains final results before disconnecting its interrupt handler.
After kernelet death the host discards delivery and releases its own memory references when access ends.
A timeout alone gives no evidence that Linux has stopped using a page.

## Validation and evidence

For a queue initialized to W1, F, W2, mark the reserved positions ready in each of the six permutations. After each arrival remove only the longest ready prefix. All six produce W1, F, W2. This establishes the scheduling example under serialized list operations. The separate outstanding-write count is still required because dispatch order alone says nothing about device completion.

| Injected schedule | Observation required |
|---|---|
| Fail local page mapping, then fail admission after local acceptance | The first failure restores dirty state. The second invokes one error callback and clears writeback. |
| Read two pages, complete child two first and fail child one | Neither page is marked up to date. Both page locks become available. |
| Hold the first write in preparation, enqueue a flush and another write | The flush stays behind the first placeholder. Later writes stay off the device until flush completion. |
| Remove the disk just before and just after local publication | Before publication the caller rolls back with no callback. After publication exactly one completion arrives, even if host submission fails. |
| Finish child one inline and fail allocation for child two | Parent survives the inline callback. One final error releases all references. |
| Remove the device during copy-back and repeat with forced client exit | No callback reaches a dead instance. A live client sees one terminal result after access ends. |
| Repeat a partition read at the final legal block and one block beyond | The first touches only the assigned range. The second reaches no Linux device. |

Compare native VirtIO, two-stage copies and a path that copies only on the host using the same backing extent, block sizes, outstanding depth and cache settings. Report copies and CPU time per operation alongside throughput, p95 latency and flush latency. For durability, write a numbered block, wait for flush, simulate power loss on a disposable test target and verify the last acknowledged generation. A throughput run cannot establish persistence.

## Open questions and decision

Pending review. Can the pool retain one slice independently of the BIO without exposing neighboring bytes? Does synchronous staging consume too much time under the page lock? Instrument lock hold time and rejected enqueues before adopting a direct path. Keep filesystem-level writeback error reporting as an explicit integration dependency for any end-to-end sync guarantee.
