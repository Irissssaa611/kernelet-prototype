# Lifetime and Resource Bounds

A DMA buffer submitted with a request must stay allocated until every host
access to it has ended — even if the frontend drops its handles,
forgets the tag, or the kernelet instance terminates without running a
single destructor.

This document describes the retention records that make this guarantee,
the state machine that governs each accepted request,
and the bounds that prevent any one kernelet from consuming unbounded
host resources.

## Dual retention

When a request carrying DMA buffers is accepted, two independent records
protect the same underlying storage.

**vOSTD pending reference.**
Held in the kernelet's address space.
Prevents the local DMA `Arc` from being dropped in a way that would release
the underlying frames for reuse or retyping.
A reference is established before host acceptance and held until the host
publishes a completion — or until the kernelet dies and the reference is
abandoned with the rest of the instance's private state.

**Host lease.**
Held by the host framework in host kernel memory.
Keeps the **grant** — the host allocation backing the DMA frames — alive
independently of the kernelet instance.
The lease contains page-range descriptions and host-owned state; it holds
no pointer to a kernelet `Arc`, destructor, callback, or allocator.

Both records must be in place before the host dispatches the request.
Neither record depends on the frontend retaining a handle, awaiting a
completion, or running a destructor.

## Request lifetime

Every accepted request moves through the same state machine:

```mermaid
stateDiagram-v2
    [*] --> Prepared: retain backing and reserve quota
    Prepared --> Active: host accepts and dispatches
    Prepared --> Released: rejected or dropped before acceptance
    Active --> Retired: all backend accesses end
    Retired --> Released: live vOSTD processes final record
    Active --> Detached: kernelet dies
    Retired --> Detached: kernelet dies
    Detached --> Released: no backend access remains
```

**Prepared.**
The frontend has called `try_submit`.
The request metadata has been captured, vOSTD holds pending references to
the DMA buffers, and the host framework has checked the admission conditions.
Quota has been reserved.
The host has not yet dispatched the request to a backend.

**Active.**
The host has accepted the request, recorded the host-side lease, and
dispatched it to a backend worker.
Linux I/O may be in flight — `bio` structures reference the retained pages,
and the device may be accessing them through DMA.

**Retired.**
Every backend access has ended: all `bio` callbacks have fired, any bounce
copy-back has finished, and no host code holds an access handle into the
buffer.
The host framework publishes the completion and releases the host lease.
For a live kernelet, vOSTD receives the retirement record, releases its
pending reference, and makes the reply available for draining.

**Released.**
The buffer is no longer retained by either side.
For a live kernelet, the frontend has consumed the completion and the
buffer can be reused or dropped normally.
For a dead kernelet, the host has torn down the grant mapping and the
physical pages have been returned to the host allocator.

**Detached.**
The kernelet instance has died while the request was Active or Retired.
The host rejects new work, stops carriers using the existing eviction
mechanism, detaches all notification routes, and destroys the instance's
tenant memory mappings — except for grants still held by outstanding leases.
No destructor runs in the dead instance.
After the last lease is retired, the remaining grants are released.

---

## Death and teardown

Kernelet death is not a cooperative shutdown.
The instance may have been killed by the holder, or it may have panicked
and been terminated by the endovisor.
The frontend's `Drop` implementations, panic handlers, and worker tasks
never execute.

The host framework handles teardown through its existing records:

1. **Stop admission.** The instance is marked non-accepting.
   No new requests are admitted.
2. **Evict carriers.** Every Linux task running a kernelet vCPU is stopped.
   The mechanism is the same eviction used for ordinary kernelet shutdown;
   TypedIO adds no new stop path.
3. **Detach notifications.** All IRQ bindings are invalidated.
   No further interrupts are delivered to the dead instance.
4. **Wait for retirement.** Outstanding host leases remain until every
   backend access ends. No lease can be released while a `bio` still
   references its pages, while a DMA transfer is in flight, or while a
   bounce copy-back has not finished.
5. **Release grants.** After all leases are retired, the grants are released
   to the host allocator. The instance's private state and heap —
   including any forgotten vOSTD pending references — are abandoned
   without being touched.

The key property: **step 5 never touches kernelet memory**.
Grant release operates on host-owned records.
The dead instance's address space is no longer mapped when the grants
are freed, so a dangling reference from a retired lease cannot access
freed memory.

## Resource bounds

Every resource a request consumes is charged to the originating kernelet
and reserved before the request is accepted.
A rejected request rolls back its provisional reservations;
an accepted request owns its resources until retirement.

| Resource | What is charged | When reserved |
|---|---|---|
| DMA retention slots | Each DMA buffer attached to an in-flight request | During admission |
| Request slots | Each in-flight request (queue depth) | Before dispatch |
| Completion records | One per accepted request | During queue open |
| Grant pages | The full grant containing any retained buffer range | During admission |
| Worker slots | Queued and executing backend handlers | During dispatch |

Limits are **per-instance** (one kernelet cannot starve others) and backed
by **host-wide** limits (repeatedly killing and restarting kernelets cannot
accumulate unbounded retired grants).

**Charging the whole grant.**
The current prototype frees a grant as a unit.
A 4 KiB read that retains one page of a 2 MiB grant charges the full 2 MiB
against the kernelet's limit until retirement.
Accounting must charge this full extent, not just the requested range.

**Workers and CPU time.**
Worker execution does not inherit the carrier's Linux control-group
membership.
TypedIO's admission quotas bound request concurrency and retained memory
but do not enforce per-instance CPU time or Linux memory limits on shared
worker threads.
Preserving CPU attribution requires explicit adapter support and is outside
the initial guarantee.

## Quarantine

Some Linux I/O has no bounded completion guarantee.
A `bio` submitted to a slow or malfunctioning device may never finish;
a host user-copy operation (`copy_from_user`) may sleep indefinitely on a
faulting page.

The host cannot force completion in these cases.
There is no unconditional wall-clock bound for arbitrary Linux I/O,
and a timeout **cannot authorize freeing memory still accessible by a device**.

Instead, the host **quarantines** the allocation:
it keeps the grant charged, refuses admission for the affected kernelet
as its limits are reached, and reports the outstanding resource.
This preserves memory safety — the device never accesses freed memory —
while making the availability limitation explicit.
Backends with a bounded reset contract (a device-specific path to cancel
all outstanding operations) can provide a bound; otherwise, quarantine is
the safe default.

## Cancellation is not quiescence

`Queue::cancel` requests that the backend stop work on a particular
operation.
It does not establish **quiescence** — the condition in which all current
accesses have ended and no new access can begin.

Unstarted work can terminate immediately.
Submitted Linux I/O retains its storage until the `bio` completes or a
backend-specific reset proves no future access will occur.
Safe backend APIs cannot release a retained DMA buffer early because
borrowed host views cannot outlive their request, and asynchronous Linux
wrappers consume the entire `HostRequest` into a framework-owned record of
outstanding I/O.

Completion publication waits for all such accesses to end, even if the
backend calls `finish_error` earlier.

## What does not belong here

- How DMA buffers are allocated, mapped, and synchronized:
  [DMA buffers](dma-buffers.md).
- How the queue accepts and drains requests:
  [Request pipeline](../request-pipeline/README.md).
- Exact signatures for retention hooks, cancel, and quota configuration:
  [Interface specifications](../interface-spec/README.md).

## What's next

[Request pipeline](../request-pipeline/README.md) follows a request from `try_submit`
through host admission, backend dispatch, completion publication, and
IRQ-driven draining — the stages that use the retention and lifetime
guarantees established here.