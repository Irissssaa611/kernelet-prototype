# Lifetime and resource bounds

A frontend can forget a handle, a backend can retain a buffer, and a kernelet can stop without running destructors. Trusted image and host records track these lifetimes independently. Closed queues have a cleanup owner independent of the frontend. None of these mechanisms supplies forced cancellation of arbitrary Linux I/O.

## Retaining and retiring requests

A [buffer slot](kernelet-buffers.md#buffer-slots) protects two ownership systems. The image’s **pending reference** is a cloned `USegment`, retaining untyped frames against freeing and retyping. The host’s **lease** owns Linux page references and accesses pages independently of their former grant addresses. It contains no pointer to an image-local owner, allocator, or destructor.

Frame lifetime differs from suballocation lifetime. A pool can reuse a byte range while its backing frames remain allocated. Block prevents that reuse by retaining the submitted BIO until completion and ending host buffer access before publishing completion. The generic framework does not enforce that device-specific ordering for separately owned buffers and completers.

**Retirement** records a request’s final result. **Return** ends host ownership of one buffer and publishes its slot number. **Release** processes that return in the image and drops pending frame references. **Detachment** disables service routing and delivery during sandbox teardown. `RETIRE_QUEUE` is a separate final acknowledgement that removes a closed, drained queue from the host registry.

| Event | Image ownership | Host ownership |
|---|---|---|
| Encoding | Original buffer and provisional slot clone | No accepted lease |
| Decode failure | Slot rollback; caller retains its request | Provisional page references released without returns |
| Acceptance | Pending slot outlives original message | Lease owns resolved Linux pages |
| Host return | Slot clone remains until drained | Pages released; slot remains `Returned` |
| Successful pop | Returned frames removed and released | Return acknowledged; slot becomes `Free` |
| Sandbox death | Image heap may be abandoned | Accepted leases survive independently |

Admission commits before backend dispatch, even for inline completion. The host gate serializes acceptance on one queue. Image transaction numbers prevent rollback from removing later slot owners. Request credits remain occupied through unread results; slots remain occupied through return acknowledgement. A protocol reply can prove host access ended without proving that all local buffer capacity has already been restored.

The image reserves its fixed registry entry and cleanup line at queue opening. Dropping the queue sends `CLOSE_QUEUE`, binds the host source to the cleanup line, releases the frontend binding, and marks the registry entry closed. No allocation is needed to transfer cleanup ownership. Host closure rejects new submissions, marks occupied records cancelled, and retires unread endpoint-bearing replies; it does not revoke accepted buffers or wait for their owners.

vOSTD invokes the registered transport cleanup callback on device interrupts and timer ticks. Each pass examines at most 64 queue entries and, for each closed queue whose cleanup gate is available, drains one saved result or one `POP` batch. A batch contains at most one completion and 16 returns. Frame owners are dropped outside the state lock; discarded endpoint replies close roles without allocating image handles. A failed rearm or busy cleanup gate cannot strand cleanup because timer ticks continue it.

`RETIRE_QUEUE` reports `EBUSY` until the queue is closed, every request record is free, and every buffer slot is free. Successful retirement removes the host registry reference; the image then removes its entry. The single-queue Block attachment counts the closed queue until this acknowledgement, preventing a replacement queue’s flush from bypassing old writes.

Sandbox death stops carriers through the existing [stop mechanism](../design/stopping-a-kernelet.md). The endovisor detaches TypedIO before stack/grant teardown. Rust first clears notification routing and the synchronous service handle, then removes registry ownership, revokes guest endpoint roles and abandoned reservations, closes queues, and invokes backend detach callbacks. Backend work and surviving peer reservations retain their own resources. No callback enters the dead image.

Grant teardown removes mappings and drops the grant’s page references without waiting for leases. A lease retains only its covered pages, not the grant’s entire reserved extent. Host copies and Linux page vectors use stored page pointers after mappings and metadata disappear. Retained queue and attachment records keep their host bookkeeping alive; they do not preserve the grant mapping or require guest destructors.

The host allocator gives each dynamic allocation an embedded free-work record and a module reference. Module-initialization registry storage is the exception and is freed at module exit. Last release queues that existing record even from interrupt context; the worker frees storage and releases the module reference. Module exit destroys the dedicated work queue, waiting for a worker that may just have released the final reference. This prevents code from disappearing during a late callback or deferred free. A consequence is that the module cannot be unloaded until that deferred work has run: an unload attempted immediately after the last user exits can fail with `EAGAIN`, and the test harness retries it.

Cancellation requests cleanup; it does not establish **quiescence**, meaning that all accesses have ended and no future access can start. Unstarted Block work checks cancellation before Linux submission, while active I/O retains its buffers until completion. A held Vsock receive is completed by the router’s `cancelled` callback. That callback cannot stop Linux I/O that is in flight, so there is no guaranteed wall-clock bound on queue retirement.

## Resource bounds

Queue opening reserves `D` request/result credits, `S` buffer slots, `S × P` page-pointer entries, completion and return rings, a 4096-byte capture buffer, and a 4192-byte pop-output buffer. The ABI limits `D` to 256, `S` to 1024, and `P` to 256. Each instance permits at most 16 attachments, 64 registered queues, and 1024 endpoint IDs at a time. Closed queues still consume the queue limit until retirement; forgotten live handles keep their registry entries.

The image also reserves tags, depth-sized saved-result slots, and `D + 1` boxed pop records at queue opening. Cancellation can retain a record without forcing an allocation during a later pop; normal dispatch recycles records into the pool. Each `POP` releases at most `16 × P` frame references. These bounds constrain per-pass cleanup work; they do not guarantee a small total memory footprint at maximum settings. Overlapping leases consume separate slots and page-pointer entries even when they retain the same physical page. No TypedIO quota deduplicates unique retained pages.

Block adds prepared-I/O contexts and bounded vector arrays, limited by the single queue’s outstanding credits. Each request is at most 1 MiB with at most 32 protocol segments; the trusted adapter additionally bounds its page vectors to 8192. The sequencer reserves its waiting storage before callbacks can need it. Retry, flush continuation, and final frees use embedded work records rather than fallible interrupt-time allocation.

**Current limitation.** The Asterinas block frontend’s BIO stage is unbounded, like the native VirtIO block driver’s stage. The BIO layer treats refusal as an I/O failure, so bounded staging produced `EBUSY` from `fsync`. Staging reuses each submitted BIO’s intrusive node; two fixed head slots retain a split remainder and a blocked retry, so queue growth requires no allocation under its IRQ-disabling lock. Host admission remains bounded, but those limits do not bound the number of accepted BIOs waiting in the image. End-to-end backpressure requires a BIO-layer contract change.

Pipe storage is host-owned and zeroed before use. Capacity is a power of two from 4 KiB through 16 MiB; Vsock defaults to 1 MiB per direction and selects the smaller peer capacity. Endpoint and reservation ownership retain storage across copies and peer shutdown. The router bounds guest contexts to 64, host sockets to 256, and flows to 8320 globally, with up to 128 flows per guest attachment and a separate 128 host-loopback budget, plus 256 event slots per guest context. One sandbox can attach only one Vsock context, so it cannot multiply its allowance. A guest/host flow charges the guest budget; a guest/guest flow charges both guests (once for same-CID loopback). These are fixed-count limits rather than a complete host-wide byte budget.

<div class="background">

**Linux: memory-control-group charging.** Accounted kernel allocation flags charge memory to a control group. A worker does not necessarily belong to the group that caused its work, so Linux also provides an active memory-group scope for allocating on another group’s behalf. Retaining that scope preserves allocation attribution across deferred execution; it does not move the worker’s scheduling identity.

</div>

Attachment and service paths install the sandbox’s memory-group scope. Rust allocation uses `GFP_KERNEL_ACCOUNT`; deferred closures capture and restore the active memory group. Block records retain the holder’s credentials and memory group through worker execution. Pipe allocations are charged to the active context that creates them; the connection does not split their charge between peers. Retained pages preserve their underlying Linux allocation charges after grant references disappear.

**Current limitation.** There is no complete per-sandbox worker CPU/I/O attribution policy, TypedIO-wide retained-byte quota, or holder-visible report of unique leased pages, duplicate lease references, closed queues, and deferred cleanup. These accounting issues remain in [Accounting and deferred cleanup](open-questions.md#accounting-and-deferred-cleanup).

A forgotten buffer or completer retains storage, charges, and potentially module references indefinitely. Fixed limits can stop further admission but cannot prove progress. A timeout or reset may end protocol state; it cannot authorize freeing storage still accessible to Linux or another endpoint. Sandbox teardown does not wait for that access, and there is no unconditional reclamation deadline.
