# Tasks and virtual CPUs

This chapter gives the kernelet what a real kernel has: thousands of tasks and a scheduler that decides which runs where. The hundred-line kernel has one task. A real kernel has a thread per tenant process, kernel threads for its own work, and a scheduler over them all. The chapter is shorter than you might expect, because the kernelet brings its own.

## Two levels

The design has **two levels**. Linux schedules a sandbox's **virtual CPUs**, a handful per sandbox, and knows nothing else about it. On each virtual CPU, the kernelet's own scheduler decides which kernelet task runs, for how long, and what preempts what.

```mermaid
flowchart TB
    subgraph K[" "]
        k0["<b>level 2: inside the sandbox, the kernelet's scheduler</b>"] ~~~ rq0
        k0 ~~~ rq1
        rq0["run queue of vCPU 0<br/>task A · task B · task C"] --> pick0["picks one"]
        rq1["run queue of vCPU 1<br/>task D · task E"] --> pick1["picks one"]
    end
    subgraph L[" "]
        l0["<b>level 1: Linux's scheduler</b>"] ~~~ c0
        l0 ~~~ c1
        l0 ~~~ o
        c0["carrier of vCPU 0<br/>(a Linux task)"]
        c1["carrier of vCPU 1<br/>(a Linux task)"]
        o["every other Linux task"]
    end
    pick0 ~~~ l0
    pick1 ~~~ l0
    pick0 -. runs on .-> c0
    pick1 -. runs on .-> c1
```

A **virtual CPU** is one of the processors a sandbox is given when it is created; a **carrier** carries one of them for the sandbox's whole life. Whatever the virtual CPU does, that Linux task does it: it runs the kernelet's tasks one after another, enters user mode for whichever tenant thread the kernelet picked, and sleeps in Linux when the virtual CPU has nothing to run. Which physical processor the carrier is on is Linux's business and changes without notice; the virtual CPU moves with it.

## The kernelet's tasks are its own

vOSTD's task layer is the real OSTD's code: a task is a function, a stack and a saved register set; switching tasks saves one set of callee-saved registers and loads another; waiting is a matter of OSTD's own wait queues. None of it involves Linux, which never sees a kernelet task at all. The two places where the machine shows through are the stack and the context switch, and both are familiar from [Two stacks](two-stacks.md#the-switch).

*Simplified from `vostd/src/task/mod.rs` and `vostd/src/task/kernel_stack.rs`: `build`, `KernelStack`.*

```rust
pub fn build(self) -> Result<Task> {
    let kstack = KernelStack::new_with_guard_page()?;          // the kstack_alloc service
    let mut ctx = TaskContext::new();
    ctx.set_instruction_pointer(kernel_task_entry_wrapper as usize);   // where the first switch lands
    ctx.set_stack_pointer(kstack.end_vaddr() - 16);
    Ok(Task { func: ..., data: ..., ctx, kstack, ... })
}

impl KernelStack {
    pub(super) fn new_with_guard_page() -> Result<Self> {
        let base = unsafe { (svc().kstack_alloc)() } as Vaddr;  // from the endovisor's pool
        if base == 0 { return Err(Error::NoMemory); }
        Ok(Self { base, size: crate::vcpu::vrec().task_stack_size })
    }
}
```

The context switch is OSTD's `switch.S`, byte for byte: save eight words (the stack pointer, six callee-saved registers and the return address), load eight, return on the other stack. It is the same idea as the endovisor's `klet_switch`, written on the Rust side, and it switches between two *kernelet* stacks, which is why the endovisor neither sees nor cares which of the kernelet's tasks is current. The endovisor remembers only where the kernelet was when it last left, and resumes there.

The kernel proper chooses the policy. It implements OSTD's `Scheduler` trait, a run queue per CPU with `enqueue`, `pick_next` and `update_current`, and registers it with `inject_scheduler` before it creates any task; OSTD calls those functions without knowing the type, which is how a scheduler written for a bare-metal kernel runs unchanged in a kernelet. If the kernel proper registers none, OSTD's own first-in-first-out scheduler is used, which is what the hundred-line kernel gets.

A test shows that the policy is the kernelet's and not Linux's. The test kernel in `poc/kernels/sched/src/lib.rs` injects a strict-priority scheduler with round-robin inside each level, a policy that Linux's fair scheduler, under which every carrier runs, would never produce, and the test `make -C poc sched-policy` checks every one of its switches against a model of the policy. Two user threads on the same vCPU loop without system calls. The test requires a tick-driven switch in each direction.

## The virtual CPU record

A carrier and the kernelet need a small amount of shared state per virtual CPU, and they need the kernelet to find it fast, since "which CPU am I on" is on the hottest path a kernel has. The **virtual CPU record** is that state: a C-layout structure the endovisor owns and both sides write.

*Simplified from `endovisor/kernelet.h`: `klet_vcpu_rec`.*

```c
struct klet_vcpu_rec {
	u32 vcpu_id;            /* which virtual CPU this is: CpuId::current() reads it */
	u32 nr_vcpus;
	u32 dispatch;           // a virtual IRQ batch is starting or running
	u32 preempt_info;       /* OSTD's preemption word: guard count and need-preempt bit */
	u32 irq_off;            // explicit mask and local IRQ guard count
	u64 virq_ip;            /* where an upcall interrupted the kernelet: the next chapter */
	u64 space;              /* the tenant address space this vCPU has activated: see tenant memory */
	u64 stack_limit;        /* the bottom of the current task's kernelet stack */
	u64 grant;              // host-issued time slice grant at byte 48
	u64 last_irq_mask;      // last guard that masked an enabled vCPU
	atomic_t pending __aligned(64);
	atomic64_t kernel_ticks; /* watch samples in kernel mode awaiting delivery */
	atomic64_t user_ticks;   /* watch samples in guest userspace awaiting delivery */
	u64 stolen_ns;          // time off CPU during kernelet execution
	u64 irq_stack_top;      // exclusive upper bound of the bootstrap and IRQ stack
	u64 irq_stack_size;     // bytes in the vCPU stack
	u64 task_stack_size;    // bytes returned by kstack_alloc
};
```

The endovisor publishes a nonzero `grant` only when Linux defers a pending reschedule.
Bit 0 selects the return point, with 0 for the last preemption guard and 1 for the end of an IRQ batch.
The remaining bits identify the grant. Zero means no grant.
vOSTD passes the complete identifier to [`slice_yield`](../endovisor/carrier-scheduling.md#grant-indication-and-return-service).

The record occupies the last 128 bytes of the fixed part of the carrier.
A flexible array follows it.
The endovisor charges the carrier and its array to the memory cgroup selected at sandbox creation,
even if Linux moves the carrier task to a different group after admission.
Before the first guest instruction on each vCPU, the endovisor copies the instance's relocated template of static CPU-local cells into that array.
The first cache line of the record holds the local guard counts.
Remote senders write `pending` on the second line, so posting an interrupt does not displace the line containing those counts.

<div class="background">

**Linux: per-processor data and `%gs`.** Linux keeps a block of variables per host processor.
On x86-64 the kernel GS base selects the current processor's block.
A GS-relative load at the same displacement therefore reads a different slot after Linux migrates a carrier.

</div>

The endovisor publishes the displacement of one pointer in `BootArgs.gs_vrec`.
When a carrier attaches or resumes, the endovisor writes the address of its embedded record into the local slot.
It clears the slot on switch-out and detach.
Linux still uses `task_struct.carrier_hooks` to find the carrier.
The guest can go directly to its record.

*Simplified from `vostd/src/vcpu.rs`, function `vrec`.*

```rust
let offset = GS_VREC.load(Ordering::Relaxed);
let rec: *const VcpuRec;
unsafe {
    asm!("mov {rec}, gs:[{offset}]", rec = out(reg) rec, offset = in(reg) offset);
    &*rec
}
```

A [static cell](../vostd/vcpu-local-state.md) declared by `cpu_local_cell!` lies at the record address plus 128 bytes plus its offset in the template.
A host migration leaves that address valid.
A guest kernel upcall also returns to the interrupted vCPU.
A guest scheduling point can change vCPUs, so vOSTD resolves a fresh address after such a point.

A naturally aligned integer up to eight bytes needs one instruction to read or write its value on x86-64.
Other copies run with local virtual interrupts masked.
Separately constructed `CpuLocalCell` values and objects declared by `cpu_local!` keep indexed storage.
This lets a caller use `get_on_cpu` for a shareable remote object.

## Starting, idling, kicking

A machine's processors are started at boot, halted when idle, and interrupted when another processor wants their attention. A virtual CPU does the same three things through three services.

### Starting

Virtual CPU 0 starts with the sandbox, and the others start when the kernel proper asks for them, as secondary processors do on a machine. The carrier of virtual CPU 0 enters the image at `kernelet_entry`. The others wait in the [resume hook's first trip](carriers.md#entering-the-kernelet) until the kernel proper, as it would on a machine, registers an entry function for the secondary processors with `register_ap_entry`. vOSTD then calls `vcpu_boot(i)` for each, the endovisor wakes the waiting carrier, and it enters the image at `vcpu_entry`, runs the registered function, and falls into the idle loop below.

A sibling can queue a task on an application processor while its bootstrap callback is still registering per-CPU timer and scheduler state. vOSTD records the request and lets the callback finish. The idle loop makes the first task switch explicitly. Switching earlier would discard the bootstrap stack and skip the remaining initialization.

### Idling

A virtual CPU with nothing to run calls `vcpu_idle`, and its carrier sleeps in Linux until something is pending. Spinning would burn the sandbox's share of a real processor for nothing. The sleep is *killable*, so that `SIGKILL` ends it, which is how a sandbox is stopped.

Before calling the host, vOSTD masks local virtual interrupt delivery and checks `need_preempt`. A KICK already handled by the guest sets that bit, so the vCPU skips the call and checks the run queue again. A later KICK stays pending until the host has checked for it or woken the carrier. The mask affects only guest delivery. Linux interrupts and wakeups remain enabled.

*Simplified from `endovisor/carrier.c`: `klet_do_vcpu_idle`.*

```c
static void klet_do_vcpu_idle(struct klet_carrier *c, u64 deadline_ns)
{
	set_current_state(TASK_KILLABLE | TASK_FREEZABLE | TASK_NOLOAD);   /* 1. announce the sleep: killable, may be frozen for suspend, not counted in the load average */
	WRITE_ONCE(c->idle, true);                            /* 2. mark the vCPU idle */
	smp_mb();
	if (!atomic_read(&c->vrec.pending) && !inst->dying)   /* 3. only then look */
		schedule_hrtimeout(&timeout, HRTIMER_MODE_REL);   /*    and sleep, at most until the deadline */
	__set_current_state(TASK_RUNNING);
	WRITE_ONCE(c->idle, false);
	atomic_or(KLET_VIRQ_TICK, &c->vrec.pending);          /* time passed: the timer callbacks are owed a run */
}
```

The order of the first three lines is the one every Linux sleep uses so that no wake-up is lost: the sleeper marks itself, *then* checks; the waker sets the bit, *then* checks the mark. One of the two always sees the other.

The scheduler's code shows where both of the remaining services are called: `reschedule` idles this virtual CPU when its run queue is empty, and `set_need_preempt` kicks another. `reschedule` takes the scheduling decision as a closure, so that `yield_now`, `park_current` and the others share its loop and differ only in the decision.

*Simplified from `vostd/src/task/scheduler/mod.rs`: `reschedule`, `set_need_preempt`.*

```rust
fn set_need_preempt(cpu_id: CpuId) {
    let guard = disable_preempt();
    if guard.current_cpu() == cpu_id {
        cpu_local::set_need_preempt();           // this vCPU: just set the flag
    } else {
        crate::vcpu::kick(cpu_id.into());        // another: the vcpu_kick service
    }
}

fn reschedule<F>(mut f: F)                       // the heart of every scheduling decision
where F: FnMut(&mut dyn LocalRunQueue) -> ReschedAction {
    let mut spins = 0;
    let next_task = loop {
        crate::vcpu::deliver_pending_no_switch();
        let mut action = ReschedAction::DoNothing;
        scheduler_singleton().mut_local_rq_with(&mut |rq| {
            action = f(rq);
            if !matches!(action, ReschedAction::CancelPark) {
                cpu_local::clear_need_preempt();
            }
        });
        match action {
            ReschedAction::DoNothing | ReschedAction::CancelPark => return,
            ReschedAction::Retry => {            // nothing runnable here
                if spins < IDLE_SPINS { spins += 1; spin_loop(); } else { crate::vcpu::idle(0); }
            }
            ReschedAction::SwitchTo(next) => break next,
        }
    };
    processor::switch_to_task(next_task);
}
```

`Retry` means the run queue is empty: the virtual CPU spins a little, in case a sibling is about to enqueue something, and then calls `vcpu_idle` (a deadline of zero means at most one millisecond, the length of a tick). When the sleep ends, `vcpu_idle` has marked a tick pending, so the timer callbacks run, the closure runs again, and either finds a task or sleeps again.

### Kicking

When the kernelet's scheduler puts a task on another virtual CPU's run queue, that virtual CPU should notice soon, as a machine would be told by an inter-processor interrupt. vOSTD calls `vcpu_kick(i)`, which sets a KICK bit in the target's record and does whichever of three things gets it seen: wakes the carrier if it is asleep in `vcpu_idle`, flags it if it is in user mode, or, if it is running kernelet code on another processor right now, sends that processor an interrupt that makes the kick be delivered at once instead of at the watch timer's next tick. `set_need_preempt` above is where the scheduler calls it.

## One carrier, many threads

A carrier runs many tenant threads in turn, so two things a thread owns must change with it: its address space and its floating-point and vector registers.

A virtual CPU runs the threads of many tenant processes in turn, and each process has its own address space. The kernel proper, as on a machine, activates the right `VmSpace` before it runs a thread; in vOSTD, `activate` records the space in the virtual CPU's record (the `space` field above), and the carrier switches to that process's Linux address space on its next trip to user mode. The switch itself is [`klet_space_adopt`](tenant-memory-on-linux-page-tables.md#the-address-space-switch), which [both hooks](into-user-mode-and-back.md#putting-the-registers-where-linux-will-find-them) call just before they apply the registers.

Linux preserves the carrier's floating-point and vector registers across scheduling and temporary use by the host kernel. A carrier may switch tenants before returning to user mode. Linux therefore completes any pending restore when the carrier attaches, when it resumes on a CPU and when the host kernel finishes borrowing its registers.

<div class="background">

**x86: extended state.** `XSAVE` saves selected register groups into an aligned memory area. Its header records which groups contain noninitial state. `XRSTOR` uses that header to restore registers or initialize them. The legacy `FXSAVE` and `FXRSTOR` instructions use a fixed 512-byte image.

</div>

The kernel proper tracks each thread's registers with `CpuSync`. If the same thread resumes after an ordinary syscall, the registers stay live. When another thread takes over, vOSTD saves the outgoing thread's registers if its memory copy is stale. Before the incoming thread enters user mode, vOSTD loads its registers directly from its private [`FpuContext`](../vostd/fpu-state-management.md).

Signal return and ptrace update a private image through the existing OSTD interface. vOSTD marks the image as edited when it lends out a mutable view. Before restoring an edited image it checks the component mask, header and MXCSR control bits. A hardware save clears the marker. Ordinary tenant switches therefore need no staging copy or content checks.

If the image is invalid, vOSTD loads initial registers and reports a general-protection fault through the user exception path before the tenant runs. The kernel proper delivers `SIGSEGV`. The pre-user hook and user entry run with virtual interrupts masked, so the same vCPU consumes the pending fault.

<div class="recap">

**Recap.** Linux schedules a sandbox's virtual CPUs, each carried by one Linux task.
The kernelet's own scheduler picks the task that runs on each vCPU.
Tasks, stacks and the context switch are OSTD's own code.
The endovisor supplies the stack memory.
Using the displacement in `BootArgs.gs_vrec`, vOSTD reads the running carrier's record pointer with one GS-relative load.
A virtual CPU is started with `vcpu_boot`, sleeps in Linux with `vcpu_idle` under a lost-wake-up-proof protocol, and is prodded with `vcpu_kick`.

</div>
