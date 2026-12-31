# Virtual interrupts

The kernelet's scheduler needs interrupts, and Linux leaves it none; this chapter gives it virtual ones. A time slice ends because a timer interrupt fires, and a wake-up on another processor is noticed because an interrupt arrives there. But Linux owns the interrupt controller, the vector table and every physical line, and nothing in vOSTD can register a handler for any of them.

## Bits in a record

A virtual interrupt is a bit in the `pending` word of a [virtual CPU's record](tasks-and-virtual-cpus.md#the-virtual-cpu-record). The endovisor sets it from interrupt context or from another processor. The kernelet's handler for it runs as kernelet code on that virtual CPU's carrier, never in Linux's interrupt context, soon after. The endovisor raises the bits below.

| bit | meaning | set by |
|---|---|---|
| TICK | this processor's watch period (the watch timer's one-millisecond period, below) expired while this carrier was current; also raised whenever the virtual CPU wakes from `vcpu_idle` | the watch timer, below; `vcpu_idle` on waking |
| KICK | another virtual CPU wants this one to look at its run queue | the `vcpu_kick` service |
| CONSOLE | input is available for the serial TTY on vCPU 0 | the sandbox descriptor when a host process queues console bytes |
| BALLOON | vCPU 0 should [return free pages](the-kernelet-abi.md#resizing-the-grant) | the endovisor's Linux shrinker |
| LINES | at least one device line of the sandbox is pending | the TypedIO host framework, when a queue or pipe has something to report |

TICK and KICK stand in for hardware interrupts the kernel proper already handles. The kernel proper's *timer callbacks*, functions it registers with OSTD to run on every timer interrupt, run from TICK as they would from a hardware timer interrupt. One of them, registered by OSTD when the kernel proper calls `enable_preemption_on_cpu`, calls the injected run queue's `update_current(Tick)` and sets *need-preempt*, a bit in OSTD's preemption word meaning *switch tasks at the next chance*, if the run queue asks for it. KICK makes the virtual CPU ask its scheduler whether something more urgent has become runnable.

Linux initiates memory reclaim through BALLOON. The endovisor asks vOSTD on vCPU 0 to select free pages and return them to Linux.

LINES carries device interrupts. One bit cannot name a device, so the sandbox also has a record of four 64-bit words, one bit for each of 256 *device lines*, whose address is in the boot arguments. The host sets a line’s bit in that record and then raises LINES on the vCPU that last armed the line’s source. vOSTD’s handler takes the words and runs the callbacks registered on each pending line, as OSTD’s `IrqLine` does for a hardware line. [TypedIO interrupts](../typedio/interrupts.md) describes who owns a line and when the host raises it. After the callbacks, vOSTD invokes the same bottom half as for a tick. A block completion can therefore run before the next tick. Unlike KICK, LINES does not set need-preempt: a callback that wakes a task goes through the scheduler, which sets the bit itself if the woken task should run. Setting it for every device interrupt would make a vCPU whose only runnable task was interrupted switch to its idle task, and the idle task sleeps until the next tick.

Several watch ticks can arrive while a vCPU has virtual interrupts masked. The endovisor increments `user_ticks` when the watch interrupts guest userspace and `kernel_ticks` for other samples on the carrier. vOSTD drains the two counters when it takes TICK. Asterinas charges each batch to the corresponding CPU clock. An idle wake without a watch sample checks pending deadlines and charges zero CPU time.

vOSTD computes the kernelet's *jiffies*, its count of ticks since boot, from the cycle counter rather than by counting ticks, because a virtual CPU that Linux has not scheduled gets none.

A virtual interrupt may run while the interrupted task holds a preemption guard. The guard delays the guest task switch that a handler may request. Only the virtual IRQ mask blocks interrupt delivery on an otherwise eligible guest stack. The chapter's closing section lists the paths by which a bit reaches its handler; each path has a section of its own first.

## The watch timer

<div class="background">

**Linux: high-resolution timers and preemption notifiers.** An [`hrtimer`](https://elixir.bootlin.com/linux/v6.12/source/kernel/time/hrtimer.c) is a timer whose callback runs in interrupt context, normally on the processor that armed it. A *pinned* timer is guaranteed to stay there. A *hard* one runs in the interrupt itself even on a real-time kernel, a kernel built to run most interrupt work in threads.

A timer callback can make the interrupted code resume somewhere else. The timer interrupt publishes the registers of whatever it interrupted, and a callback reads them with [`get_irq_regs()`](https://elixir.bootlin.com/linux/v6.12/source/include/asm-generic/irq_regs.h), which is how Linux's profiler samples programs; a callback that changes the saved instruction pointer makes the interrupt return somewhere else.

A **preemption notifier** ([`preempt_notifier_register()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/sched/core.c#L4866)) is a pair of callbacks Linux runs for one task every time it switches that task out of a processor and in to one; KVM, Linux's own hypervisor, uses it to load a virtual CPU's state onto the processor it is switched in on and to save it when it is switched out. Notifiers are compiled in only if another configuration option requires them (`CONFIG_PREEMPT_NOTIFIERS` cannot be turned on by itself); the patch's `CONFIG_KERNELET` requires it.

</div>

The **watch timer** raises periodic virtual timer interrupts. The endovisor arms a pinned, hard timer
on the current processor when a carrier attaches. The carrier's preemption notifier arms the timer
on each processor where Linux subsequently runs it. The timer stops when it fires without a live carrier.

At each one-millisecond expiry, the endovisor calls `klet_virq_raise` to raise TICK. A [kick](#the-kicks-interrupt) uses a separate interrupt and leaves the periodic deadline unchanged.

Raising a virtual interrupt sets its pending bit. It also wakes a carrier asleep in `vcpu_idle`
or flags a carrier in `KLET_USER` so the resume hook checks for pending events.

Before redirecting the interrupted instruction to an upcall, the endovisor checks that
`klet_in_image_text` places it in the guest image and `klet_in_kernelet` confirms that the carrier
is running guest code. A carrier in a Linux service may hold host locks and must finish the service first.

When the carrier is in kernelet code with virtual IRQs enabled and enough stack space, the endovisor redirects the saved instruction pointer.

*Simplified from `endovisor/irq_return.c`.*

```c
static void klet_redirect(struct klet_carrier *c, struct pt_regs *regs)
{
	c->upcall.ip = regs->ip;
	c->upcall.flags = regs->flags;
	c->upcall.irq_off = READ_ONCE(c->vrec.irq_off);
	WRITE_ONCE(c->vrec.irq_off, KLET_IRQ_EXPLICIT);
	regs->flags &= ~X86_EFLAGS_AC;
	regs->ip = (unsigned long)c->inst->entry->virq_entry;
}
```

The host considers the impending dispatch when deciding whether to grant a [time slice extension](../endovisor/carrier-scheduling.md).
It sets `dispatch` before the first upcall instruction. vOSTD clears it and returns any matching grant at the end of each batch, including an empty upcall.

At each task switch vOSTD publishes the lower bound of the new stack while virtual IRQs are masked. The endovisor checks that the interrupted stack pointer lies within the published stack and has room below it. A short stack leaves the event pending.

On a task stack the threshold is Linux's `THREAD_SIZE` plus 1 KiB for the guest register save and the call into the stack switch. During bootstrap and nested delivery, callbacks share the interrupted stack, so the allowance above `THREAD_SIZE` is 16 KiB. These are budgets for permitting an asynchronous upcall. Linux can interrupt the guest independently of this check. Although ordinary device handlers switch to a host IRQ stack, interrupt entry, return and possible host scheduling still use the interrupted stack.

## The upcall

When the endovisor redirects a virtual interrupt, the carrier resumes kernelet code at the **upcall** stub.
Linux may schedule another task before the first upcall instruction.
The [guest return check](../endovisor/carrier-scheduling.md#eligible-interrupt-returns) makes that scheduling decision
before resuming the carrier, even when virtual interrupts are masked.

The assembly stub saves the general registers and entry flags on the interrupted stack. It calls a Rust function and resumes at the address that function returns. For an interrupt or a successful page fault retry, the stub restores the original AC bit from the carrier's record. For a failed copy it keeps AC clear and returns to the recovery instruction.

Two build settings keep the stub short. The kernelet is built without vector instructions, so there is no vector state to save. The kernelet, like Linux, is compiled without a red zone, the 128 bytes below the stack pointer that user-mode code may use without moving it, so the stub may push below the interrupted `rsp`.

The excerpt is in Intel syntax, destination first, as Rust's `global_asm!` has it; the [stack switch](two-stacks.md#the-switch) was in AT&T syntax, the GNU assembler's default, source first.

*Simplified from `vostd/src/vcpu.rs`: `klet_virq_entry`, `klet_virq_body`.*

```asm
klet_virq_entry:
    lea rsp, [rsp - 8]       ; a slot for the interrupted instruction pointer (lea, not sub: sub would change the flags)
    pushfq                   ; entry flags with AC cleared by the carrier
    cld                      ; Rust requires the direction flag clear
    push rdi ... push r15    ; every general register but rsp
    mov rbp, rsp
    mov rdi, rsp             ; pass the saved registers and flags
    and rsp, -16             ; align for the call
    call klet_virq_body      ; returns the instruction pointer to resume at
    mov rsp, rbp
    mov [rsp + 128], rax     ; into the slot: 15 registers and the flags (128 bytes) above rsp
    pop r15 ... pop rdi
    popfq
    ret                      ; resume or recover at the address returned by klet_virq_body
```

```rust
extern "C" fn klet_virq_body(saved: &mut UpcallFrame) -> u64 {
    let rec = vrec();
    let info = unsafe { rec.upcall.read_volatile() };
    let ip = info.ip;
    assert!(IMAGE_TEXT_LO <= ip && ip < IMAGE_TEXT_HI);

    let resume = if info.vector != 0 {
        unsafe {
            (&raw mut (*rec.upcall).vector).write_volatile(0);
            rec.irq_off.get().write_volatile(info.irq_off);
        }
        trap::handle_kernel_page_fault(saved.general, info)
    } else {
        dispatch_irqs(rec, PrivilegeLevel::Kernel);
        crate::task::preempt::cpu_local::unmask_without_delivery();
        ip
    };
    if resume == ip {
        saved.flags |= info.flags & RFLAGS_AC;
    }
    resume as u64
}

extern "C" fn run_handlers(rec: &VcpuRec, interrupted: PrivilegeLevel) {
    let nested = crate::irq::InterruptLevel::current().is_interrupt_context();
    loop {
        let pending = rec.pending.swap(0, Ordering::AcqRel);
        if pending == 0 {
            if !nested && rec.dispatch.load(Ordering::Relaxed) != 0 {
                end_dispatch(rec);
            }
            break;
        }
        if !nested { rec.dispatch.store(1, Ordering::Release); }
        if pending & VIRQ_TICK != 0 {
            let user = rec.user_ticks.swap(0, Ordering::AcqRel);
            let kernel = rec.kernel_ticks.swap(0, Ordering::AcqRel);
            // Each batch runs the timer callbacks in its interrupted mode.
            let deliver = |samples, mode| crate::irq::enter(|| {
                crate::timer::call_timer_callback_functions(samples);
                crate::irq::run_bottom_half(crate::irq::TIMER_VECTOR);
            }, mode);
            if user != 0 { deliver(user, PrivilegeLevel::User); }
            if kernel != 0 { deliver(kernel, PrivilegeLevel::Kernel); }
            if user == 0 && kernel == 0 { deliver(0, interrupted); }
        }
        if pending & VIRQ_BALLOON != 0 { crate::irq::enter(crate::mm::frame::allocator::inflate, interrupted); }
        if pending & VIRQ_CONSOLE != 0 { crate::irq::enter(crate::console::notify_input, interrupted); }
        if pending & VIRQ_LINES != 0 {
            crate::irq::enter(|| { crate::irq::dispatch_lines(); crate::irq::run_bottom_half(crate::irq::DEVICE_LINE_VECTOR); }, interrupted);
        }
        if pending & VIRQ_KICK != 0 { cpu_local::set_need_preempt(); }
        if !nested { end_dispatch(rec); }
    }
}
```

The check against the image's text range catches a bug in the endovisor's bookkeeping, so that a wrong address stops the kernelet instead of being jumped to. The host is trusted, so this is not a defense against it.

The same entry thresholds apply to [kernel page faults](what-vostd-adds-on-top.md#copying-to-and-from-the-tenant). With less room, a registered copy instruction goes straight to recovery.

When delivering the fault, the carrier sets `vector` to 14. The stub copies the record to the interrupted stack, clears the vector and restores the previous virtual IRQ mask before invoking OSTD. A nested fault may then reuse the carrier's record. A fault in an IRQ callback uses the space below the callback's live frames and retains the IRQ mask.

### Where callbacks run

Both the asynchronous stub and synchronous drains call `dispatch_irqs` with virtual IRQs masked. The stack switch checks whether the current stack pointer already lies on the vCPU stack. During bootstrap it does, so the handler continues below the live frames. After the first task switch, the bootstrap context never resumes. The switch saves the task stack pointer, loads `irq_stack_top`, calls `run_handlers` and restores the task stack pointer.

The original RIP and registers stay on the interrupted stack. vOSTD masks delivery during each stack switch. On exit the stub restores the interrupted stack before clearing the explicit mask. Another upcall can then arrive during the old stub's final instructions without overwriting any live callback frames. A host context switch preserves the carrier's current stack pointer. A guest handler may ask for a task switch, but it must return before vOSTD switches tasks.

### Nested delivery

The first-level (L1) bottom half runs with guest preemption disabled. vOSTD acquires an IRQ guard before clearing the dispatcher's explicit mask. Asterinas can then drop that guard to run softirq callbacks with virtual interrupts enabled. When the handler returns its guard, vOSTD sets the explicit mask again before dropping it.

A host redirect or a synchronous drain in that interval runs below the live L1 frames. The host checks the interrupted stack before redirecting. A synchronous drain leaves the event pending if less than half the 64 KiB IRQ stack remains. The outer loop checks again after the callback returns.

The second-level (L2) bottom half records IRQ statistics with interrupts masked. An event raised at L2 waits for the next pass through the dispatch loop. Only the outer dispatcher clears `dispatch` and returns any host slice granted to that batch. Each upcall copies the host's register snapshot before allowing another redirect to reuse the slot.

Asterinas runs pending softirqs for up to five rounds at L1. If work remains after five rounds or the scheduler requests a yield, the per-CPU `softirqd` thread takes over. A nested device interrupt can mark more work pending without invoking a softirq callback recursively.

## Guest scheduling points

A timer handler can request a task switch, but the upcall always returns to the interrupted kernel instruction. Even if a tick arrives between looking up the vCPU record and incrementing its guard count, the increment still applies to that vCPU. Linux can move the carrier to a different physical CPU without changing the record.

Like OSTD, vOSTD checks for preemption before entering user mode and at explicit scheduling points in guest kernel code. A long kernel loop must provide such a point if it wants other tasks on the same vCPU to run. A timer can still run callbacks during the loop.

The scheduler drains pending interrupts before inspecting the run queue. It clears `need_preempt` under the queue lock once it has considered the runnable tasks. If a wakeup cancels a park before that decision, the request stays set. A KICK delivered after the queue unlock can set the bit again. The vCPU [checks it before sleeping](tasks-and-virtual-cpus.md#idling).

## Interrupts off, and guards

Two separate fields in the record stand for the two ways a kernel defers work. As on a machine, masking interrupts holds off the handler, and a preemption guard holds off only the task switch.

- In `irq_off`, bit 31 masks interrupts explicitly during startup or an upcall.
  Bits 0–30 count live IRQ guards.
  The endovisor delivers asynchronous interrupts only when the entire word is zero.
- The low 31 bits of `preempt_info` count preemption guards, including those held by spin locks that disable preemption.
  A lock that disables virtual interrupts increments the guard count in `irq_off`.
  What a guard *means* is that no task switch happens on this virtual CPU while it is held.
  An explicit `might_preempt` check sees the guard count and leaves the request pending.
  Dropping the guard does not schedule.

The endovisor sets the explicit bit on the carrier's own processor before redirecting it.
Taking a guard increments the count without disturbing that bit. The L1 bottom half can explicitly transfer the mask to its guard.
The matching return clears only the explicit bit.
If two guards are released out of order, the remaining count still masks delivery.

The `last_irq_mask` field records where a guard last changed `irq_off` from zero to nonzero.
A guard acquired while the explicit bit is set leaves that location unchanged.
If another guard would overflow the 31-bit count, vOSTD stops the sandbox directly.
The default panic handler would try to take another IRQ guard.

Only the local vCPU updates `preempt_info`.
An upcall can request a task switch by changing the high bit while a task is updating its guard count.
A separate load, add and store could overwrite that request.
vOSTD uses a single read-modify-write instruction (`add`, `sub`, `and` or `or`) for each update so an interrupt cannot split it.

For example, an ordinary spin lock keeps the current task on this vCPU, but its timer callback can still run. If both use the same lock, the interrupted task cannot unlock until the callback returns, and the callback cannot return until the task unlocks. Use `lock.disable_irq().lock()` on the interrupted path for data shared with a local interrupt handler. vOSTD also masks IRQs around multi-instruction CPU-local copies to avoid torn reads.

## Delivery when interrupts are unmasked

When the last IRQ guard drops without an explicit mask, vOSTD unmasks before polling for pending events. An asynchronous upcall that wins this race consumes the same pending bits. If work remains, vOSTD sets the explicit bit and checks the guard count again. An intervening upcall may have left a guard on this vCPU. Only a zero count permits a synchronous drain. Clearing the explicit bit afterward preserves any outstanding guards.

A multi-instruction CPU-local copy uses a shorter path.
If it masked interrupts, it restores the previous state with `unmask_without_delivery()`.
This leaves pending events for the next delivery opportunity so that a copy inside a handler cannot dispatch another handler recursively.

## Delivery on the return from user mode

When the watch interrupts guest userspace, the endovisor saves the tenant's registers and returns `KLET_RUN_USER_EVENT` from `user_run`. If it finds an event before the tenant enters userspace, it returns `KLET_RUN_KERNEL_EVENT`. In both cases vOSTD transfers the user-entry guard to the explicit mask before draining pending events. This lets the L1 bottom half unmask interrupts without exposing the saved context during the transfer.

With virtual interrupts unmasked, vOSTD calls `has_kernel_event`. Asterinas first lets the scheduler run a worker that may queue a timer signal. When the interrupted thread resumes, it checks for that signal before running another user instruction. A kernel that saves registers in its callback can report a pending event immediately and schedule after saving them.

Before [entering user mode again](into-user-mode-and-back.md), vOSTD checks `might_preempt` with virtual interrupts enabled. A CPU-bound application can therefore lose its time slice even if it never issues a system call. The check precedes `pre_user_run`, where the scheduler test kernel loads the selected thread's floating-point state.

Neither the flag nor the bit can be lost in a race. The [exit loop](carrier-hooks.md#the-patch-hunk-by-hunk) preserves a flag set while the hook is already running. `user_run` publishes `KLET_USER` and then reads `pending`, while `klet_virq_raise` sets the bit and then reads the state; as with idling, one of the two always sees the other, so a bit raised just as the carrier leaves is never stranded.

## The kick's interrupt

After posting KICK, the endovisor calls `kick_process` for a remote carrier running guest kernel code.
Linux sends a reschedule IPI if that carrier is running on another CPU.
The [guest return check](../endovisor/carrier-scheduling.md#eligible-interrupt-returns)
can deliver KICK on return from that IPI. If the carrier moved, or virtual interrupts are masked,
the bit remains pending until the next delivery opportunity.

A kick whose bit is already set does nothing at all, so a thousand kicks before the bit is taken cost one delivery.

## When a bit is delivered

vOSTD handles pending bits in an upcall, when it unmasks virtual interrupts, on return from user mode or `vcpu_idle`, and at the start of a scheduling decision. The first of these paths to run takes the bit. Even when a pending KICK prevents sleep, `vcpu_idle` returns with a TICK so that timer callbacks can check their deadlines.

The watch period is a polling interval. Linux can delay the timer interrupt or keep the carrier off the processor, so the period gives no upper bound on delivery time.

```mermaid
flowchart TB
    t["watch timer fires<br/>(interrupt context)"] --> raise["set TICK in the record<br/>flag the carrier if in user mode"]
    raise --> where{"what was interrupted?"}
    where -- "user mode" --> flag["resume hook saves user context,<br/>vOSTD handles events,<br/>vOSTD checks before user entry"]
    where -- "kernelet code, virtual IRQs enabled,<br/>stack to spare" --> redir["saved ip := virq_entry<br/>irq_off := KLET_IRQ_EXPLICIT"]
    where -- "virtual IRQs masked, too little stack,<br/>a service, Linux, or no registers" --> pend["leave the bit pending"]
    redir --> stub["virq_entry: push all,<br/>klet_virq_body"]
    stub --> h["TICK: timer callbacks;<br/>KICK: set need-preempt"]
    h --> ret["irq_off &= GUARD_COUNT_MASK<br/>restore registers and resume the same kernel task"]
    pend --> later["delivered at unmask,<br/>return from user mode or idle,<br/>the next decision or firing"]
```

<div class="recap">

**Recap.** The watch timer raises TICK and `vcpu_kick` raises KICK. The endovisor can redirect guest kernel code to an upcall when virtual interrupts are enabled and the stack has room. The upcall runs the handlers and resumes the interrupted task. A request to switch tasks waits for a guest scheduling point, including the next entry into user mode. Linux schedules the carrier independently.

</div>

TypedIO device bottom halves use synthetic vector `0x21`, distinct from timer vector `0x20`. A device delivery alone does not request preemption. When its callback makes a task runnable, the wake-up goes through the injected scheduler, which decides whether to request preemption, exactly as in OSTD.
