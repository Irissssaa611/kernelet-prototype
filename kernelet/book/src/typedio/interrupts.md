# Interrupt delivery and completion draining

An interrupt tells a driver to inspect a source; it does not identify a waiting task. A **source** is a TypedIO queue or pipe endpoint with its own latched event flags and notification binding. The proposed vOSTD `IrqLine` interface dispatches source notifications to frontend callbacks. Frontend workers drain results and update socket readiness; the frontend decides which tasks to wake.

<div class="background">

**OSTD: IRQ callbacks.** An IRQ line has an identity and callback registrations. OSTD’s `IrqLine::alloc`, `on_active`, and `num` allocate a line, register a callback, and return its number. Cloning shares the identity but does not copy registrations; dropping a handle removes that handle’s registrations. The last identity reference releases the number. The proposed vOSTD interface follows these ownership rules. Its callbacks run with local virtual interrupts masked; Linux hardware interrupts remain enabled.

</div>

Current `vostd/src/irq/mod.rs` provides interrupt context and masking, but no `IrqLine`. In `vostd/src/vcpu.rs`, `VIRQ_LINES` currently requests rescheduling. The mechanism below extends that handler; it is proposed work.

## Binding a queue to an IRQ line

vOSTD allocates line numbers 0 through 255, private to each instance. The host maintains four atomic 64-bit words in a per-instance shared **pending-lines record**. Each bit identifies one line. The endovisor passes the record’s address in the boot arguments, alongside the existing balloon record. The record is distinct from each vCPU’s coalesced `VIRQ_LINES` bit and from each source’s event flags.

The frontend allocates a line, registers its callback, and binds its source through `BIND_IRQ`. The host validates the source’s ownership and line number. Binding leaves delivery suppressed. A source’s preferred target is the vCPU that most recently bound or rearmed it; if that vCPU is unavailable, the host chooses an online vCPU. This is a virtual CPU identity, not the physical CPU on which Linux currently schedules its carrier.

When an armed source publishes an eligible event, the host first retains the event in the source, sets the line bit in the shared record, and calls `klet_virq_raise(carrier, KLET_VIRQ_LINES)` for the selected carrier. It suppresses further delivery for that source until rearming. The carrier reference must remain valid through the raise operation. Pending events survive suppression and virtual IRQ masking.

On `VIRQ_LINES`, vOSTD atomically swaps each shared word to zero and invokes callbacks for its set bits through `crate::irq::enter`, as the current handler does for console input. Atomic exchange cannot erase a bit published afterward: that publication remains in the record and raises another virtual interrupt. Several sources may share one line; every callback on it inspects its own source. Because the record is shared across the instance, a different vCPU draining it can claim a bit first. Callbacks must not depend on strict affinity to the preferred target.

OSTD’s callback signature takes `&TrapFrame`, a processor-context record. Current vOSTD interrupt dispatch receives a vCPU record and privilege level, including on synchronous drains, but no complete trap frame. The exact callback context to supply on those paths remains [an interface obligation](open-questions.md#irq-context-and-route-retirement). TypedIO callbacks only schedule work and must not assume a complete saved register set.

*Proposed queue event flags. Repeated occurrences coalesce; none of these bits is a record count. `BindError` reports an invalid or unavailable route; its exact variants belong to the shared notification contract.*

```rust
bitflags::bitflags! {
    pub struct QueueEvents: u8 {
        const COMPLETION_AVAILABLE = 1 << 0;
        const CAPACITY_AVAILABLE = 1 << 1;
        const BUFFER_RETURNED = 1 << 2;
    }
}
impl<P: Protocol> Queue<P> {
    pub fn bind_irq(&self, line: &IrqLine) -> Result<(), BindError>;
    pub fn take_events(&self) -> QueueEvents;
    pub fn rearm_irq(&self) -> bool;
}
```

`COMPLETION_AVAILABLE` means a result was published. `BUFFER_RETURNED` means the host returned at least one buffer slot; draining must process returns even if there is no result. `CAPACITY_AVAILABLE` prompts a retry after submission failed for lack of request credit or free buffer slots. Capacity is advisory because another submitter may consume it first. Failure detection and recording the submitter’s capacity demand must be atomic with capacity publication. A multi-buffer request must not lose its retry notification when only some needed slots have returned.

`take_events` takes and clears the flags and suppresses delivery while the worker services the source. It does not remove completion or return records. `rearm_irq` enables delivery only if no completion, unprocessed return, or unhandled cause remains. The check and enable step use the same host lock as publication. Pending work makes rearm return `false`, with delivery still suppressed.

*Proposed frontend setup. `service` owns preallocated worker state; `schedule` is nonblocking and preserves a reschedule that arrives while the worker is running.*

```rust
let mut irq = IrqLine::alloc()?;
let weak_service = Arc::downgrade(&service);
irq.on_active(move |_| {
    if let Some(service) = weak_service.upgrade() {
        service.schedule();
    }
});
queue.bind_irq(&irq)?;
service.schedule();
// Retain this handle: a clone alone does not retain its registrations.
```

A newly bound queue may already contain work. The explicit first schedule drains it before enabling delivery. Polling drivers may leave a queue unbound. Queues, bindings, and callback registrations have bounded allocation limits; a request does not receive its own line.

## Draining and re-enabling notifications

The host publishes records before latching their causes, using release/acquire synchronization. An interrupt is only a prompt to inspect those records. It is not the memory barrier that publishes a completion.

*Proposed worker loop, omitting the production work budget. `pending.complete` dispatches a tagged result outside the pending-table lock; `handle_state_changes` prompts blocked submitters to retry.*

```rust
loop {
    let events = queue.take_events();
    while let Some(done) = queue.try_pop_completion() {
        pending.complete(done.tag, done.result);
    }
    handle_state_changes(events);
    if queue.rearm_irq() {
        break;
    }
}
```

Suppose a completion arrives after the worker observes an empty queue. Delivery is suppressed, but rearming sees the new record and returns `false`. If publication instead follows successful rearming, it raises the line. Neither outcome requires another completion to wake the worker.

The proposed `POP` service returns zero or one completion, at most 16 buffer-return records, and a flag indicating more returns. The image half releases those slots before returning to its caller. A `None` completion therefore does not prove that all returns were processed; rearming checks the remaining records. Returning frame references is legal in this context and requires no destructor worker.

Use one serialized worker per live queue. Its top-half callback only schedules service. A worker limits records and time per pass; if its budget expires, it schedules another pass before returning with delivery suppressed. Taking events also lets an active polling worker suppress notifications; an already queued IRQ may still run harmlessly. The worker uses the same rearm handshake before becoming idle.

Live queues process returns through `try_pop_completion` and `cancel`. When a frontend drops a queue with occupied slots, the image half retains its slot table on a global closed-queue list. vOSTD’s own IRQ dispatch drains returns for those closed queues independently of frontend callbacks. This path must have a bounded drain and continuation policy, and it must retain notification routing until the last slot is released. The precise registration and continuation mechanism remains [to be specified](open-questions.md#irq-context-and-route-retirement).

## Waiting belongs to the frontend

A synchronous frontend can keep a local `Pending<R>` containing a result slot and wait queue. Before submission it inserts that slot in its tag table, so an inline or concurrent completion can find it. Synchronous rejection removes the provisional entry and rolls back its charge. After acceptance, abandoning the waiting handle leaves the table entry available for completion dispatch.

The worker stores the result under the slot lock, releases the lock, and wakes waiters. OSTD’s `WaitQueue::wait_until` registers a waiter and checks again before sleeping. It is an uninterruptible primitive; socket frontends instead use Asterinas’s signal-aware waiting interfaces. No host or queue lock spans a wait.

Batch completion uses the same worker to update a completed list or remaining count. Waiting for one result, any result, or all results does not change host request ownership.

## Removing interrupt bindings

Queue closure, endpoint drop or transfer, rebinding, and kernelet death all affect routes even though attachments are fixed for an instance’s lifetime. Moving an endpoint does not move the sender’s instance-local IRQ registration: the destination must establish its own route and rearm it.

Before a line number can be reused, the implementation must stop old publication and synchronize pending-line dispatch and callback removal. The shared bitset contains line numbers, not generations; a generation check alone cannot distinguish an old bit from a new use of that number. The exact unbind API and synchronization protocol remain [open](open-questions.md#irq-context-and-route-retirement). Retaining closed-queue cleanup routes must not retain frontend callbacks that reference destroyed driver state.

Frontend shutdown also synchronizes queued worker execution before destroying its state. Callback removal cannot wait for itself from inside the callback. On kernelet death the host disables further acceptance and notification, stops using guest callback state, and retains host records until outstanding work finishes. No host completion calls into a dead instance.
