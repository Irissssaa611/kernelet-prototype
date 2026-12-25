# Lifetime and resource bounds

Memory safety must not depend on driver cleanup. A frontend can forget a handle, a backend can retain a buffer, and a kernelet can stop before running any destructor. Trusted image and host records track these lifetimes independently. Reclamation of a closed queue also has an owner independent of the frontend.

## Retaining and retiring requests

The two halves of a [buffer slot](kernelet-buffers.md#buffer-slots) protect different ownership systems. The image’s **pending reference** is a cloned `USegment`, which retains untyped frames against freeing and retyping. The host’s **lease** owns Linux page references and accesses those pages independently of their former grant addresses. A lease contains no pointer to an image-local owner, destructor or allocator.

Frame lifetime differs from suballocation lifetime. A pool can reuse a byte range while its backing frames remain untyped and allocated. The block frontend prevents that reuse by retaining the submitted BIO until its completion; the block adapter must end access before that completion. Pending frame references alone cannot prevent later I/O from using the same pool range.

**Retirement** records a request’s final result. **Return** ends host ownership of one buffer and publishes its slot number. **Release** processes that return in the image and drops the pending frame references. **Detachment** stops admission and delivery to a dead image. These events are not interchangeable.

| Event | Image ownership | Host ownership |
|---|---|---|
| Encoding | Original buffer plus provisional slot clone | No accepted lease |
| Decode failure | Rollback drops the slot clone; caller keeps its request | Provisional page references are released without returns |
| Acceptance | Slot clone survives the original message | Lease owns the resolved Linux pages |
| Host return | Slot clone remains until processed | Page references are dropped; return record remains |
| Image release | Slot clone is dropped and slot becomes reusable | Return has been consumed |
| Death at any stage | Heap and slot tables may be abandoned | Provisional work unwinds; accepted leases remain independent |

The acceptance transaction records host ownership before invoking the backend, including when a request completes inline. Admission and the decision to detach must be synchronized. A host return racing the submission response cannot permit premature image slot reuse. After rejection neither side retains provisional ownership; after acceptance exactly one completion right and one owner per lease govern cleanup.

For live queues, `try_pop_completion` and `cancel` release at most a bounded batch of returned slots per drain. A result can be consumed before an earlier return record is processed. If the protocol requires return before completion, observing that result proves host access ended; it does not prove buffer capacity has already been restored.

When the last frontend queue handle closes, the host stops acceptance and marks outstanding requests for cancellation. It waits for their backend owners to finish rather than reclaiming their resources forcibly. The image half keeps any occupied slot table on its global closed-queue list. vOSTD’s IRQ path processes returns for those queues, using a cleanup route independent of frontend callbacks. Frame-reference release needs no sleeping destructor worker. Closed queues and their cleanup routes remain charged until no pending slot or operation references them.

Sandbox death first stops admission and carriers through the existing [stop mechanism](../design/stopping-a-kernelet.md). After carriers stop, the endovisor invokes the TypedIO detach hook before releasing grant pages. The hook disables notifications and calls `Backend::detached` once for the caller; it does not wait for outstanding I/O. Tenant mapping teardown and balloon-work draining remain prerequisites for releasing the grant’s own mappings and references.

The grant is a reserved address range with individually owned Linux pages. Teardown removes those mappings, clears metadata links and drops the grant’s page references. Outstanding leases keep only the pages they cover. They use retained page pointers through host mappings and never depend on the destroyed grant metadata. Sandbox teardown does not wait for leases, and an unleased page need not remain allocated because a different page is leased.

Host queue, attachment and instance records remain reference-counted while requests, leases, handlers, adapters, callbacks or notification operations can reach them. Unread records may be discarded after closure or detachment, but discarding a record cannot destroy a live lease or completion owner. The last release must be safe in its execution context. Live host records also retain the endovisor module so that unloading cannot remove code still needed by an I/O callback. Retaining a host instance record does not retain its grant mapping.

Cancellation requests cleanup; it does not establish **quiescence**, meaning that all accesses have ended and no future access can start. A Linux adapter owns its buffers until I/O and any required copy-back end, even after cancellation or detachment. Attachment destruction additionally waits for adapter state, running callbacks and notification references, not merely empty request and buffer counts. No metadata lock spans backend calls, payload copies or waits.

## Resource bounds

Queue opening reserves request records, completion storage, capture storage, buffer slots, per-slot page-pointer arrays and return records. For depth `D`, slot count `S` and page limit `P`, there are `D` request/completion credits and capacity for at most `S × P` lease page references. All size products and sums are checked before allocation. Preparation consumes these bounds before host acceptance; rollback restores them. A permanently oversized request is rejected rather than reported as temporary congestion.

A request credit remains charged through the unread completion. A buffer slot remains charged until its return is processed, independently of the request credit. A closed queue retains its charge while cleanup remains. Reopening the single-queue block attachment must not bypass old writes or outstanding cleanup. Instance limits require host-wide backing limits so that repeated creation and death cannot accumulate unlimited retained pages and host records.

Account separately for backed grant pages, leased pages, page-list metadata, request/reply storage, return records, pipe capacity and adapter state. Overlapping leases still consume separate slots and page-pointer entries. The implementation must define whether retained-page quota counts unique pages or lease references; until then it must reserve enough for every reference and cannot use overlap to evade admission limits. After sandbox destruction, the remaining pages and records stay charged to the originating accounting owner. They do not imply retention of the grant’s entire reserved virtual extent.

Byte-pipe storage is host-owned, zeroed before assignment to a pipe, and charged independently of either grant. Endpoint and reservation ownership retain it through copies and peer shutdown. Adapter allocations and deferred work also need bounds and accounting beyond the generic queue’s fixed storage. `defer` may fail to allocate a work item; the backend must preserve ownership and complete the request with an error when it cannot schedule the work. Completion and buffer-return paths themselves cannot allocate or sleep.

Handlers normally execute inline on carriers. Explicitly deferred work runs on Linux workers, whose control-group membership does not automatically become the caller’s. Kernel allocation flags and retained accounting ownership must charge memory appropriately; generic TypedIO limits alone do not guarantee per-instance worker CPU time or Linux I/O attribution. Exact adapter-work limits, cleanup scheduling resources and holder-visible diagnostics remain implementation requirements, not guarantees supplied by the current queue API.

There is no unconditional wall-clock reclamation bound for arbitrary Linux I/O. A timeout can request cancellation but cannot authorize freeing pages still in use. A leaked buffer or unfinished operation retains its pages and records, consumes its limits and can block further admission. A backend reset can shorten that lifetime only when its adapter proves quiescence. This availability limitation persists after sandbox teardown; it does not delay teardown itself.
