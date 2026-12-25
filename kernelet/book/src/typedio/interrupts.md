# Interrupt delivery and completion draining

An interrupt tells a driver that a device needs service; it need not identify a waiting task. TypedIO delivers queue and pipe notifications through OSTD’s `IrqLine` callback interface. The frontend driver drains results or checks readiness, then chooses whether to run a completion callback, schedule work, or wake a task. Neither the host nor vOSTD maintains task-wakeup registrations for TypedIO requests.

<div class="background">

**OSTD: IRQ callbacks.** `IrqLine::alloc` allocates an interrupt line, and `on_active` registers a callback taking `&TrapFrame`, the saved processor context. Callbacks execute with local interrupts disabled and should do only short, non-blocking work; this is the *top half* of interrupt handling. A driver can defer the remaining work to a worker or a *bottom half*. The line handle owns its callback registrations: dropping it removes those callbacks, while cloning a line shares the line identity but does not copy its registrations. See OSTD’s [IRQ model](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/irq/mod.rs) and [IrqLine implementation](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/irq/top_half.rs).

</div>

## Binding a queue to an IRQ line

The frontend allocates a line, registers its callback, and binds the queue to that line. vOSTD translates the binding into an authorized host notification route containing the instance, resource generation, line identity, and target vCPU. The host sees no Rust callback address. Delivery enters vOSTD, which looks up the local line and invokes its callbacks.

*Proposed queue events and IRQ methods for `Queue`. The `bitflags!` macro defines a set that can contain several notification causes at once.*

```rust
bitflags::bitflags! {
    /// Pending reasons to service a queue, returned by `Queue::take_events`.
    pub struct QueueEvents: u8 {
        /// One or more completions were published.
        /// Drain them with `try_pop_completion`; this flag is not a count.
        const COMPLETION_AVAILABLE = 1 << 0;

        /// Submission capacity became available after `try_submit` returned
        /// `WouldBlock`: room for a request, or one or more free buffer slots.
        /// Retry `try_submit`; another submitter may have taken that capacity.
        const CAPACITY_AVAILABLE = 1 << 1;

        /// The backend returned one or more buffers.
        /// `try_pop_completion` releases them; this flag is not a count.
        const BUFFER_RETURNED = 1 << 2;
    }
}

impl<P: Protocol> Queue<P> {
    /// Binds this queue to a local IRQ line with notification delivery disabled.
    ///
    /// May allocate. After binding, schedule the driver worker to drain completions
    /// and handle pending notification causes, then call `rearm_irq`.
    /// Repeat that work if `rearm_irq` returns false.
    /// This queue will not request an interrupt until rearming succeeds.
    pub fn bind_irq(&self, line: &IrqLine) -> Result<(), BindError>;

    /// Atomically takes and clears pending `QueueEvents` flags.
    /// Leaves completion records unchanged.
    pub fn take_events(&self) -> QueueEvents;

    /// Enables notifications only if no completions, returned buffers, or
    /// unhandled causes remain.
    /// Returns false, leaving notifications suppressed, if more service is needed.
    ///
    /// Notifications stay disabled while the worker drains the queue, allowing
    /// one interrupt to cover several completions. A completion can arrive just
    /// after `try_pop_completion` returns `None`, while delivery is still disabled.
    /// Returning at that point could leave the completion queued with no interrupt
    /// to wake the worker. Always finish draining with this handshake.
    ///
    /// The check and enabling step share the host lock used for publication.
    /// Pending work makes it return false, requiring another drain pass.
    /// Otherwise it enables delivery before releasing the lock, so work published
    /// after successful rearming requests an interrupt.
    ///
    /// # Example
    ///
    /// Run this loop in one serialized driver worker after binding the queue
    /// and whenever its IRQ callback schedules work. `pending.complete` delivers
    /// each tagged result. `handle_state_changes` handles `CAPACITY_AVAILABLE`
    /// by prompting submission retries.
    ///
    /// ```rust
    /// loop {
    ///     let events = queue.take_events();
    ///     // Drain records even if COMPLETION_AVAILABLE was already cleared.
    ///     // Each call also releases the buffers that the backend has returned.
    ///     while let Some(done) = queue.try_pop_completion() {
    ///         pending.complete(done.tag, done.result);
    ///     }
    ///     handle_state_changes(events);
    ///     if queue.rearm_irq() {
    ///         break; // Later work will request an interrupt.
    ///     }
    ///     // Work arrived during draining; retry without waiting for an IRQ.
    /// }
    /// ```
    ///
    /// Scheduling must preserve an IRQ-triggered reschedule even if this worker
    /// has not returned yet. If a processing budget expires before rearming,
    /// schedule another run before returning; do not wait for an interrupt
    /// while delivery remains disabled.
    pub fn rearm_irq(&self) -> bool;
}
```

Event flags are latched: each remains set until `take_events` atomically returns and clears it, and repeated occurrences coalesce into one bit. Taking events removes no completion record. `rearm_irq` uses these flags to coordinate draining and notification delivery.

*Proposed frontend setup. `service` is an existing driver worker with preallocated work state; `schedule` is safe in interrupt context, coalesces requests, and preserves a reschedule arriving while the worker runs.*

```rust
let mut irq = IrqLine::alloc()?;
let weak_service = Arc::downgrade(&service);
irq.on_active(move |_| {
    if let Some(service) = weak_service.upgrade() {
        service.schedule();
    }
});
queue.bind_irq(&irq)?;
service.schedule(); // Start draining explicitly; this queue cannot notify yet.
// Keep `irq`, `queue`, and `service` in the frontend until shutdown.
```

Binding leaves notification delivery disabled so the frontend can process existing work before enabling interrupts. Completions or other events may already be pending; waiting for the first interrupt would leave them unprocessed. The worker runs the loop documented on `rearm_irq`, enabling delivery only when no pending work remains.

The initial implementation uses a fixed target vCPU for each line. Several queues can share one line; its callbacks schedule the corresponding service routines, which inspect their own queues. A driver retains the original line handle carrying the registrations, not just a clone. Polling drivers may leave a queue unbound and use the same completion-draining API.

Queue and pipe bindings are bounded resources; the host accounts for bindings and retained notification state. A request completion does not get its own IRQ line.

The current prototype has virtual-interrupt pending bits and upcalls, but `vostd/src/irq/mod.rs` does not yet provide `IrqLine`; `vostd/src/vcpu.rs` treats `VIRQ_LINES` as a rescheduling signal. Implementing OSTD-compatible IRQ allocation and callbacks, source routing, and the publication/rearm handshake is proposed work. The framework must retain pending source identities independently of the coalesced vCPU bit and recheck them during dispatch, so acknowledgement cannot erase a concurrent notification.

## Draining and re-enabling notifications

The host publishes the result with release/acquire synchronization before marking its notification cause pending; the interrupt itself is not a memory barrier. When delivery is enabled, it also suppresses further notifications for that source, sets the virtual-interrupt pending bit, and wakes an idle carrier. Thus an IRQ is a coalesced prompt to inspect state, not one message per completion. Completion records remain queued until consumed, even if interrupts are masked.

A single serialized service routine drains each queue. Its interrupt callback may do a small bounded amount of work directly, or schedule a worker as above. The `rearm_irq` example runs in that worker; the local pending table selects the appropriate completion action for each tag.

Draining alone is insufficient because finding the queue empty and returning from the worker are separate steps. Suppose `try_pop_completion` returns `None`, then the host publishes a completion before the worker returns. Notifications are still suppressed, so that publication does not request an interrupt; returning without rearming could leave the completion unprocessed indefinitely.

`rearm_irq` closes this gap by checking the completion queue, the unprocessed return records, and pending causes under the same host lock used for publication. If work remains, it returns `false` and the worker drains again; otherwise it enables delivery before releasing the lock. Publication therefore either leaves work for another drain pass or requests a new interrupt after rearming. Merely clearing the vCPU’s interrupt bit never consumes a completion or a source’s cause bits.

`take_events`, completion draining, and rearming use bounded, non-sleeping service operations. A production worker limits work per pass; if its budget expires, it keeps notifications suppressed and schedules another pass before returning. It must not wait for another interrupt while work remains.

Completion consumption returns submission credits; capacity notifications prompt retry of `try_submit`, without promising that another producer has not already consumed those credits. Pipe readiness interest must not gate request retirement or completion recording on application waiters: asynchronous drivers still drain abandoned requests. A polling worker can suppress IRQ delivery while actively draining, then use the same rearm handshake before becoming idle.

## Waiting belongs to the frontend

A synchronous driver wrapper can still return a local `Pending<R>` handle, but that handle is ordinary frontend state. It contains a result slot and an OSTD `WaitQueue`; neither is registered with the host. Before submission the driver inserts the slot into its tag table. Its completion worker stores the result under the slot’s lock, releases the lock, then calls `wake_all`. It removes the table entry only after dispatching that result.

*Proposed frontend-only, uninterruptible helper. `Pending::try_take` takes the stored result under a lock; the initialized driver services the queue independently of this waiting task.*

```rust
fn wait_reply<R>(pending: Pending<R>) -> Result<R, RequestError> {
    pending.waiters.wait_until(|| pending.try_take())
}
```

OSTD’s [WaitQueue::wait_until](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/ostd/src/sync/wait.rs) registers a local waiter and rechecks the condition before sleeping, so completion between the initial check and sleep is not lost. No queue lock is held while waiting.

For a batch, the same completion worker updates a shared completed list or remaining-count and wakes a batch wait queue; the caller can wait for any result or all results without serializing device completion. Abandoning a local waiting handle does not prevent the worker from draining that request’s completion.

## Removing interrupt bindings

An attachment lasts as long as its kernelet, so a queue never loses its device while the kernelet runs. Only the frontend’s own shutdown and kernelet death end a binding.

Unbinding disables host routing and invalidates its generation before line reuse; stale notifications cannot reach a replacement binding. Frontend shutdown unbinds the source, unregisters callbacks, and synchronizes with queued worker execution before dropping driver state. Callback removal must synchronize with dispatch and must not run from inside that callback.

Kernelet death detaches routing and stops carriers before abandoning local callbacks; host resource retirement requires no callback into the dead instance.
