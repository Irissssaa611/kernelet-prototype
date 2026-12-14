# Interrupts and Draining

When the host publishes a completion, the frontend needs to know.
This document describes how virtual interrupts carry that notification,
how the frontend drains results without losing wakeups,
and why the rearm handshake is the mechanism that makes this correct.

## Virtual interrupt delivery

A virtual interrupt is not a hardware interrupt.
The host framework sets a pending bit on the kernelet's target vCPU and
wakes that vCPU if it is idle.
vOSTD detects the pending bit, looks up the local `IrqLine`, and invokes
its registered callbacks.

The interrupt signals "some source needs service" — it does not carry a
message, identify a request, or wake a specific task.
The frontend inspects its queues to find the actual work.

## Binding a queue to an IRQ line

The frontend allocates an `IrqLine`, registers a callback, and binds the
queue to that line:

```rust
let mut irq = IrqLine::alloc()?;
irq.on_active(move |_trap_frame| {
    service.schedule();
});
queue.bind_irq(&irq)?;
service.schedule(); // start draining; delivery is still disabled
```

`bind_irq` creates a host-side notification route containing the instance,
resource generation, line identity, and target vCPU.
The host sees no Rust callback address — delivery enters vOSTD, which
looks up the line and invokes its local callbacks.

**Delivery starts disabled.**
After binding, the queue will not request an interrupt.
The frontend explicitly schedules its service worker, which drains any
completions that may already be pending and rearms the line when done.
Waiting for the first interrupt would leave pre-existing work unprocessed.

The `IrqLine` handle that carries the callback registration must be kept
alive by the frontend.
Dropping it removes the callbacks — but the binding must be explicitly
unbound before the handle is dropped, so stale notifications cannot
reach a replacement binding.

## The draining loop

A single serialized worker drains each queue.
Its interrupt callback schedules the worker; the worker runs the loop:

```rust
loop {
    let events = queue.take_events();

    // Drain all available completions.
    while let Some(done) = queue.try_pop_completion() {
        pending.complete(done.tag, done.result);
    }

    // Handle state changes (capacity, removal).
    handle_state_changes(events);

    // Try to rearm.  If false, more work arrived during draining.
    if queue.rearm_irq() {
        break;
    }
}
```

Each iteration:
1. Take and clear the pending event flags.
2. Drain every available completion, regardless of whether
   `COMPLETION_AVAILABLE` was set — a completion published between
   `take_events` and `try_pop_completion` must still be consumed.
3. Handle `CAPACITY_AVAILABLE` (retry submissions) and `REMOVED`
   (stop new submissions, begin unbinding).
4. Attempt to rearm the IRQ line.

## The rearm handshake

The rearm handshake is the mechanism that prevents lost wakeups.

Consider this sequence without a handshake:

```
1. Frontend drains: try_pop_completion → None (queue empty)
2. Host publishes a completion
3. Host sets virtual interrupt pending bit
4. Frontend returns from worker, waits for interrupt
```

Step 4 waits on an interrupt that was already delivered in step 3.
The completion sits in the queue with no one coming to drain it.

`rearm_irq` closes this gap by checking the completion queue **under the
same host lock used for publication**, then enabling delivery before
releasing that lock:

```
1. Frontend drains: try_pop_completion → None
2. Frontend calls rearm_irq:
   a. Acquires the host publication lock
   b. Checks: any completions? any pending causes? → No
   c. Enables notification delivery
   d. Releases the lock
3. Host publishes a completion:
   a. Acquires the publication lock (waits for step 2d)
   b. Appends the completion
   c. Delivery is enabled → sets the pending bit, wakes the vCPU
   d. Releases the lock
4. Interrupt fires, worker runs, drains the completion
```

If work is found during step 2b, `rearm_irq` returns `false` and the
worker loops again instead of enabling delivery — the next publication
will find delivery already suppressed and will not request an interrupt,
but the worker is still running and will find the work.

`rearm_irq` returns `true` only when delivery has been enabled with no
work pending under the lock.

## Event flags and draining

`take_events` atomically returns and clears the flags documented in
[Queue: submission and completion](queue-submission.md).
The draining loop must drain completions even when `COMPLETION_AVAILABLE`
was not set — the flag is a hint, not a count.

`REMOVED` is a permanent state: once the attachment is removed, every
subsequent `take_events` will return `REMOVED` set.
The frontend stops new submissions, drains remaining completions,
unbinds the IRQ line, and drops the queue.

## IRQ sharing and polling

Several queues can bind to the same `IrqLine`.
The callback schedules each queue's service routine; each worker inspects
its own queue.

A frontend that does not use interrupts — a polling driver — uses the same
completion-draining API without binding an IRQ line.
It calls `try_pop_completion` on its own schedule and never rearms.

## Service worker constraints

- **Serialized.** One worker drains each queue at a time.
  The interrupt callback must coalesce reschedule requests if the worker
  is already running.
- **Bounded work.** If a processing budget expires before rearming, the
  worker schedules another pass before returning.
  It must not wait for another interrupt while work remains.
- **Non-sleeping.** Draining, `take_events`, and `rearm_irq` are bounded
  service operations that do not sleep or allocate.

## Teardown and removal

On device removal, the framework:
1. Sets the `REMOVED` flag permanently.
2. Rejects new submissions.
3. Keeps outstanding requests active until their host accesses end.

On queue unbinding:
1. The frontend drains remaining completions.
2. `unbind_irq` invalidates the host notification route and its generation.
3. The frontend drops callbacks — synchronizing with any in-flight
   callback execution — then drops the `IrqLine`.

On kernelet death:
1. The host detaches all routing without waiting for unbinding.
2. Carriers are stopped.
3. Outstanding host leases remain until retirement.
4. No callback, destructor, or completion handler runs in the dead instance.

## What does not belong here

- The queue API for submission, completion, and event flags:
  [Queue: submission and completion](queue-submission.md).
- How backends receive and complete requests:
  [Backend dispatch](backend-dispatch.md).
- Exact signatures for `IrqLine`, `bind_irq`, `rearm_irq`, and callback
  types: [Interface specifications](../interface-spec/README.md).