# Sharing a processor politely

Linux decides when a carrier runs. The kernelet decides which guest task runs on that carrier.
A guest preemption guard keeps a task on its virtual CPU (vCPU), so the task cannot migrate while using a vCPU-local reference.
Linux can still switch out the carrier or move it to another physical CPU.

## What a guest preemption guard protects

| Guest state | Can a virtual IRQ handler run? | Can the guest scheduler switch tasks? | Can Linux preempt the carrier? |
|---|---|---|---|
| Guest user code | Yes, via a return to vOSTD | Before reentering user mode | Yes |
| Ordinary guest kernel code | Yes | Only at explicit scheduling points | Yes |
| Guest preemption guard, including an ordinary spin lock | Yes | No | Yes |
| Local virtual IRQs masked, with or without a preemption guard | No | No | Yes |
| Inside a virtual IRQ handler | No nested handler | No | Yes |

A “Yes” in the last column means the guest places no restriction on Linux.
The [endovisor scheduling contract](../endovisor/carrier-scheduling.md#1-scheduling-isolation)
explains how Linux can take the processor back even from a guest that never yields.

A timer interrupt can end a user thread's slice even when it never makes a system call. In guest kernel code the same interrupt runs its callbacks and returns to the interrupted task. This follows OSTD's scheduling model. A kernel loop without scheduling points can delay its peers on the same vCPU, even while Linux continues to schedule other carriers.

`make -C poc sched-preempt` queues a peer on the lock holder's vCPU and runs one Linux competitor on each CPU. It checks that Linux takes the carrier off CPU with virtual IRQs masked, inside a deliberately long timer callback and while only the lock is held. The guest peer stays queued through unlock and another timer tick. It runs at the next explicit preemption check.

## Helping a lock holder that has lost its processor

If Linux switches out a carrier while its guest task holds a spin lock, a waiter on another vCPU
can spin for an entire host time slice. Before switching out the carrier, Linux can grant
[a short extension](../endovisor/carrier-scheduling.md#2-lock-holder-preemption) so the holder can finish.
What can the waiter do if the holder is already off the processor?

After a thousand failed attempts, the waiter calls `vcpu_on_spin` to tell the endovisor
that the holder may need a processor. Then it retries the lock.

<div class="background">

**Linux: `yield_to()`.** [`yield_to()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/sched/syscalls.c#L1468) asks the scheduler to run a named runnable task next in place of the caller, a hint the scheduler may decline. With the scheduler's default features it pushes the caller's deadline back, if other tasks share its run queue, and reschedules; it does not make Linux pick the named task. Its second argument says whether to reschedule the named task's processor as well; KVM passes true. So with the argument false, the call only gives up the caller's own turn.

</div>

The endovisor answers the hint with a directed yield in the shape of KVM's, kept cheap. It applies a limit of one call per jiffy, Linux's own scheduler tick (4 ms in this build, HZ=250), per virtual CPU. It picks the first sibling carrier of the same sandbox that is runnable but not running and passes it to `yield_to()` with the second argument false.

*Simplified from `vostd/src/sync/spin.rs`: `acquire_lock`.*

```rust
fn acquire_lock(&self) {
    let mut spins: u32 = 0;
    while !self.try_acquire_lock() {
        core::hint::spin_loop();
        spins += 1;
        if spins == SPINS_BEFORE_ON_SPIN {       // 1000
            spins = 0;
            crate::vcpu::on_spin();              // "my lock holder may not be running"
        }
    }
}
```

The lock is correct without the service: whether or not the endovisor finds a sibling to run, the loop goes on trying. A lock holder asleep in a service is not runnable, so for it the hint finds nothing.

<div class="recap">

**Recap.** A guest preemption guard delays a guest task switch. Linux can still preempt the carrier.
A waiter that spins too long tells the endovisor, which can ask Linux to run a sibling with `yield_to`.

</div>
