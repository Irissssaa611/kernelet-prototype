# Lifetime and resource bounds

Dropping frontend objects cannot be the cleanup protocol: a kernelet may forget them or stop executing entirely. Trusted vOSTD and host records therefore track accepted work independently. Drivers need no additional cleanup API to keep host accesses safe.

## Retaining and retiring requests

Two retention records protect the same bytes: the two halves of a [buffer slot](kernelet-buffers.md#buffer-slots). A trusted vOSTD pending reference retains the DMA owner, preventing local frame reuse or retyping; a host-owned lease, which the host’s `KletBuf` owns, keeps the kernelet’s grant allocated independently of instance teardown. Both records must be established before host acceptance, independently of frontend handles. Host records contain page/range descriptions and host-owned state, never a pointer to a kernelet `Arc`, destructor, callback, or allocator.

A request and its buffers end separately. **Retirement** records that the backend has finished a request, so its reply is queued. A **return** records that backend access to one buffer has ended, because the backend has dropped it. The live kernelet then *drains* both kinds of record: vOSTD processes the returns, releasing its pending references, and makes the replies available. **Detachment** disconnects a dead kernelet from host notifications and from the delivery of completions and returns.

*States of the retention of one buffer.*

```mermaid
stateDiagram-v2
    [*] --> Prepared: retain backing and reserve quota
    Prepared --> Active: host accepts and takes a lease
    Prepared --> Released: rejected or dropped before acceptance
    Active --> Returned: backend drops the buffer
    Returned --> Released: live vOSTD processes the return record
    Active --> Detached: kernelet dies
    Returned --> Detached: kernelet dies
    Detached --> Released: no backend access remains
```

After death, release also waits for carrier eviction and tenant mapping teardown.

For the overview's 4 KiB read, abandoning the frontend’s local pending handle leaves both retention records active at least until host access ends. The adapter returns the buffer only after all CPU accesses, DMA, and any read copy-back have ended, and the backend replies after that. Live vOSTD releases its pending reference when the frontend next services the queue.

Processing a return is independent of a caller waiting for a result. A live vOSTD releases a pending DMA reference when it processes the buffer’s return record; a bounded completion record remains until the driver consumes it or the instance is torn down. If the kernelet stops servicing its queue, it exhausts its request credits and buffer slots rather than gaining unlimited retained memory.

Death changes who performs reclamation. The host rejects new work, stops carriers using the existing eviction mechanism, detaches notifications, and destroys tenant mappings before releasing their allocations. The instance’s private state and heap can then be abandoned without invoking vOSTD or kernel-proper destructors. The grant allocation itself stays in a host-owned retired-allocation record until every host lease ends; no completion or return after detachment touches vOSTD's reference counts. The drop that ends the last lease does not free the allocation itself. The framework hands that work to a worker, because a buffer may be dropped where sleeping is not allowed.

The current prototype frees the grant as a unit, so even one retained page can retain the whole grant. Accounting must charge that full extent.

Acceptance and teardown share a lock-protected decision about whether the instance can accept new work. Host ownership is recorded before work is dispatched, including work that completes immediately. Every failure before acceptance rolls back prepared references; after acceptance, exactly one final completion path owns retirement, and exactly one drop ends each lease. Generation counters never wrap into reuse: exhaustion permanently disables the affected set of handle slots. Locks protect records, not payload copies, device calls, or waits.

Cancellation does not establish **quiescence**, the condition in which all current accesses have ended and no new access can begin. Unstarted work can terminate immediately; submitted Linux I/O retains its storage until completion or a backend-specific reset proves no future access. A backend gives up storage only by dropping its `KletBuf`, and it can reach the bytes only through that value, so safe backend code cannot use storage after giving it up. A Linux adapter takes ownership of the buffers that it submits and keeps them in its record of outstanding I/O until Linux has finished with the pages, so they cannot be returned earlier. An attachment is quiescent only when its requests have completed and all its buffers have been returned. A buffer that a backend keeps beyond its request therefore delays the retirement of its attachment.

## Resource bounds

**Admission** accepts work only after reserving its resources. It charges buffer slots, request and completion records, pipe capacity, the full retained allocations, and queued/running worker slots to the originating kernelet. Limits are reserved before acceptance; completions and teardown need no new allocation. Per-instance limits are backed by host-wide limits, so repeatedly killing and restarting kernelets cannot accumulate unbounded retired grants. Shared pipes are charged once to an explicitly designated attachment owner; a peer cannot evade its own request limits by sending work through them.

Worker limits bound each instance’s queued and concurrently executing handlers, backed by host-wide limits. Host-private adapter allocations and outstanding I/O records retain the originating attachment’s TypedIO accounting owner until the adapter has dropped its buffers and finished its cleanup, which can be after the request’s reply. Each buffer stays charged to the attachment that submitted it, whichever operation uses it. These quotas do not enforce per-instance CPU time or Linux memory/I/O control-group limits on shared workers: worker execution does not inherit the carrier’s controller membership. Preserving that attribution requires explicit adapter support and is outside the initial guarantee.

A timeout can fail a peer operation or request cancellation, but cannot authorize freeing memory still accessible by a device. There is no unconditional wall-clock reclamation bound for arbitrary Linux I/O or faulting host user-copy operations. Backends with a bounded reset contract can provide one; otherwise the host **quarantines** the allocation, keeping it charged and unavailable for reuse. It refuses further admission as needed and reports the outstanding resource. This preserves memory safety while making the availability limitation explicit.
