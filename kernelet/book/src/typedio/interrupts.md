# Interrupt delivery and completion draining

An interrupt tells a driver to inspect a source; it does not identify a waiting task. A **source** is a TypedIO queue or pipe endpoint with latched event flags and a notification binding. vOSTD’s `IrqLine` dispatches notifications to frontend callbacks. The frontend decides whether to drain completions, schedule a worker, or wake socket waiters.

<div class="background">

**OSTD: IRQ callbacks.** An IRQ line has an identity and callback registrations. `IrqLine::alloc`, `on_active`, and `num` allocate a line, register a callback, and return its number. Cloning shares the identity but not the registrations. Dropping a handle removes that handle’s registrations; the last identity reference releases the number. vOSTD implements these ownership rules for virtual device lines. Callbacks run with local virtual interrupts masked, while Linux hardware interrupts remain enabled.

</div>

Device delivery does not itself request preemption. In `vostd/src/vcpu.rs`, `VIRQ_LINES` dispatches device callbacks; only `VIRQ_KICK`, the rescheduling interrupt, sets the explicit need-preempt flag on that path. A callback that wakes a task goes through the scheduler, which requests preemption when needed. The first implementation also set the flag after every device interrupt. With one runnable task, Asterinas could switch to idle and sleep until the next 1 ms tick. Removing that request raised Vsock round trips from about 2,900 to 102,000 per second before further tuning; see [Performance results](performance-results.md).

## Binding a queue to an IRQ line

Each sandbox has 256 device lines. Four atomic 64-bit words form the shared **pending-lines record**, whose address the endovisor supplies in the boot arguments. A bit identifies a line; it is distinct from each vCPU’s coalesced `VIRQ_LINES` bit and each source’s event flags.

The frontend allocates a line, registers callbacks, and binds its source with `BIND_IRQ`. The host validates the source and line. Binding suppresses delivery until rearm or, for a pipe, an interest request. The preferred target is the vCPU that last bound or armed the source. The host falls back to an online carrier if that vCPU is unavailable. This is a virtual CPU identity, not the physical CPU currently running the carrier.

When an armed source publishes an eligible event, the host latches the cause, sets the shared line bit, and raises `KLET_VIRQ_LINES`. The source suppresses further IRQ delivery until rearmed. The C routing lock retains the selected carrier through the raise operation and excludes carrier removal. Source causes remain pending while delivery or virtual interrupts are masked.

On `VIRQ_LINES`, vOSTD enters IRQ context and claims pending bits. `irq/line.rs` clears each claimed bit with an atomic operation while holding the line allocator lock, and captures a strong reference to its current owner. It processes at most eight captured line owners per stack batch. Capturing ownership with the bit prevents line-number reuse during dispatch; a publication after the clear survives for a later dispatch. An empty record avoids the allocator lock and still invokes transport cleanup.

Several sources may share a line, so each callback inspects its own source. Another vCPU can claim an instance-wide bit first; callbacks cannot depend on strict affinity to the preferred target. vOSTD supplies `TrapFrame::default()` to callbacks. This is a synthetic context for a virtual device interrupt, not a captured register set, and callbacks must not interpret it as one.

*Simplified from `typedio/core/src/image/queue.rs`.*

```rust
bitflags::bitflags! {
    pub struct QueueEvents: u32 {
        const COMPLETION_AVAILABLE = abi::COMPLETION_AVAILABLE;
        const CAPACITY_AVAILABLE = abi::CAPACITY_AVAILABLE;
        const BUFFER_RETURNED = abi::BUFFER_RETURNED;
    }
}
impl<P: Protocol> Queue<P> {
    pub fn bind_irq(&self, line: &IrqLine) -> Result<(), TransportError>;
    pub fn take_events(&self) -> QueueEvents;
    pub fn rearm_irq(&self) -> bool;
    pub fn take_events_and_rearm(&self) -> bool;
}
```

`TransportError` carries a Linux errno. `COMPLETION_AVAILABLE` means a result was published. `BUFFER_RETURNED` means at least one buffer slot can be released. `CAPACITY_AVAILABLE` prompts a retry after submission lacked request credits, buffer slots, or the host’s submission gate. These bits coalesce and are not record counts. Both image and host record capacity demand with their corresponding state changes; a notification is advisory because a competing submitter can consume the capacity first.

A newly bound source can already contain work. The block driver raises its line locally to start draining; the Vsock control worker starts with its work signal set. Polling drivers can leave sources unbound. Line allocation is per source or shared group of sources, not per request. Each queue also reserves a separate line identity for cleanup after frontend closure.

## Draining and re-enabling notifications

Queue publication and rearming use the same host lock. Taking events clears causes and suppresses delivery without removing records. `rearm_irq` arms only when no unhandled cause, completion, or return remains. If publication occurs after an empty pop but before rearm, rearm returns false; publication after successful rearm raises the line. An interrupt is a prompt to inspect synchronized records, not the memory barrier that publishes them.

`POP` returns zero or one completion and at most 16 buffer-return records. The image releases returned frame references outside its queue-state lock. A call returning no completion can still release buffers and leave more returns pending. Rearm checks the remaining records, so a frontend must not equate an empty completion result with an idle queue.

`Queue::take_events_and_rearm` uses queue `REARM` mode 1 to acknowledge coalesced causes and check completion/return records in one transaction. It also clears image-local causes and checks saved completions. Callers must retry blocked submissions because this operation consumes capacity causes even when records remain. Pipe callbacks instead use endpoint `TAKE_EVENTS` mode 1, which takes events and rearms without changing outstanding byte-threshold demand. The distinction matters: queue records need draining; pipe payload stays for the application to read.

The block driver serializes its IRQ drain across vCPUs, completes at most 64 BIOs per callback, then acknowledges and rearms. A BIO is Asterinas’s block request; completion in IRQ context links its preallocated completion node into the block softirq. If rearm reports more work, the driver raises a local continuation on the same line. Staged submissions run on a kernel thread because `SUBMIT` may sleep in Linux. The callback wakes that thread after capacity returns; it never submits a new request from IRQ context.

Vsock uses a kernel thread for its two control queues. Each pass drains bounded batches, posts replacement receives, and retries queued controls before rearming. Established connections use a different path: a pipe IRQ takes and rearms both endpoint event sets and notifies the connection’s `Pollee`, Asterinas’s readiness and waiter-registration object. No data-path worker or application-memory copy is needed in that callback.

Closing an image queue calls `CLOSE_QUEUE`, rebinds it to its reserved cleanup line, and releases the frontend binding. The image registry retains the queue and occupied slots. `register_transport_cleanup` connects a bounded closed-queue pass to both device IRQ dispatch and timer ticks without making vOSTD depend on TypedIO. Each pass processes at most one completion/return batch per closed queue, across at most 64 registry entries. A busy queue lock is skipped for that pass.

After draining, cleanup attempts `RETIRE_QUEUE`. The host returns `EBUSY` while requests, leases, or unread records remain. Timer ticks provide continuation even if the cleanup route cannot rearm because records are already pending. Successful retirement removes the image registry entry and releases its cleanup line. Cleanup discards endpoint-bearing replies through a nonallocating decode path that closes their roles, so it does not depend on a surviving frontend callback.

**Current limitation.** The dispatch budget bounds each callback or cleanup pass, not the total time spent serving a continuously busy line. A block continuation can be delivered again promptly. Fairness and latency under sustained multi-source load remain a [validation question](open-questions.md#irq-context-and-route-retirement).

## Waiting belongs to the frontend

The block frontend installs its tag-to-BIO entry before entering `SUBMIT`, because completion can run before submission returns. Completion removes that entry, releases the pending-table lock, synchronizes read storage, and completes the BIO. Accepted ownership survives the departure of an application waiter; the BIO cannot be released while host I/O still accesses it.

Guest socket calls wait through Asterinas’s signal-aware polling and timeout interfaces. The caller registers before its final readiness request and releases endpoint locks before sleep. An IRQ callback wakes the registered guest task; it does not park a Linux carrier waiting for socket data. Host character-device calls use Linux wait queues directly. No queue or pipe metadata lock spans either kind of wait.

## Removing interrupt bindings

Unbinding uses `BIND_IRQ` with `UNBOUND`, whose value is `u64::MAX`. Endpoint retirement removes its route under the pipe lock; queue closure preserves a separate cleanup route. Endpoint transfer clears the sender’s route, so the recipient establishes its own binding. Host detachment disables delivery before guest state disappears.

Bindings retain an `IrqLine` clone until host publication to that route stops. Dropping a registration takes the line’s callback write lock and synchronizes with dispatch holding the read lock. A callback must not remove callbacks on its own line: that would wait for itself. The last line owner clears any pending bit under the allocator lock before releasing the number. Dispatch’s captured strong owners prevent a claimed old bit from invoking a replacement line’s callbacks.

An already delivered interrupt can still produce an empty callback after rebinding. Frontends tolerate this by inspecting their source rather than treating an IRQ as a completion count. Callbacks hold weak driver references, and pipe callbacks hold `PipeObserver` handles, which can query readiness and request notifications but cannot reserve bytes or keep a role open. Both keep callback lifetime separate from driver ownership. Worker state must likewise remain alive until the worker stops using it; unbinding alone does not stop a scheduled worker.
