# Stopping a kernelet

However a kernelet ends, every carrier stops, everything the kernelet held goes back, and Linux is left exactly as it was. A kernelet ends in one of three ways: its kernel asks to, by powering off; its kernel fails, with a panic nothing catches; or the host decides, because the operator killed it. The hard case is a carrier that is running kernelet code and will not come out.

## The shape of a death

1. The endovisor records the first exit reason and **marks** the sandbox dying under the same lock.
2. Every carrier is **stopped**, at a point where it holds nothing of Linux's.
3. When no carrier is left, the endovisor removes the tenant mappings, releases the address spaces and returns the kernelet stacks. It marks the sandbox **exited** and wakes readers of the exit record.
4. Once the sandbox has exited and the last reference to its sandbox file is gone, the endovisor **destroys** the sandbox. This releases the [grant](the-kernelet-abi.md#the-grant-and-the-direct-map) and the private image mapping. For a managed sandbox, [`KLET_RETIRE`](the-endovisor-uapi.md#the-holder-runtime) releases the reference held by the endovisor itself.

The guest may have stopped in the middle of an allocation. The endovisor can reclaim every grant page using its private array of pointers to Linux page descriptors without invoking guest destructors or reading the guest's allocator state. `free_grant` in `endovisor/sandbox.c` clears both pointers linking each page descriptor and metadata slot while the slots are still mapped. It removes the grant's kernel mapping, flushes cached translations and returns the backing pages to Linux, with the metadata pages last.

## Stopping from inside

Both the kernel proper's `poweroff` and a panic in the kernelet end in the service `stop`, which marks the instance dying and kills every carrier, its caller included. On the endovisor's side it records the exit code for the holder to read from the sandbox descriptor, marks the instance as dying, sends `SIGKILL` to every carrier, the caller included, and arms the eviction sweep if carriers remain; then the calling carrier leaves its kernelet stack for the last time.

*Simplified from `endovisor/carrier.c`: `klet_stop_instance`, `klet_svc_stop`, `klet_carrier_die`.*

```c
void klet_stop_instance(struct klet_inst *inst, u64 code)
{
	klet_end(inst, KLET_END_EXITED, code, 0);    /* every end of a sandbox goes through klet_end: the next section shows it */
}

static void klet_svc_stop(u64 code)              /* the service, called by the kernelet */
{
	klet_svc_enter(KLET_SVC_STOP, code, 0, 0);   /* klet_stop_instance, on the Linux stack */
	for (;;)
		klet_leave(c, KLET_DEAD);                /* abandon this kernelet stack for good */
}

static void klet_carrier_die(struct klet_carrier *c)
{
	klet_detach(c);                              /* current->carrier_hooks = NULL; free the stack and the records */
	if (!fatal_signal_pending(current))
		force_sig(SIGKILL);                      /* a user task can only end by Linux's own exit path */
}
```

A carrier that leaves for good dies as any process does, by a fatal signal Linux acts on. `klet_leave` with the state `DEAD` switches to the Linux stack and lands, as always, inside whichever hook entered the kernelet. That hook sees the state and calls `klet_carrier_die`, which clears the task's hooks pointer and lets Linux kill it. Linux offers a module no direct way to end a task that is not a kernel thread, so a carrier ends as any process does, by a fatal signal acted on in the exit loop; clearing it first keeps the hooks from running on a task that no longer carries anything.

In the current implementation, how a carrier stops depends on where it is when the sandbox is marked dying.

| the carrier is | what stops it |
|---|---|
| in user mode | Linux's signal handling: the carrier enters the exit loop, the resume hook sees the mark and dies |
| asleep in a service (`vcpu_idle`, or `vm_wait`, where a memory service waits for a lock) | the sleep is *killable*, so `SIGKILL` wakes it; on the way back, the service body finds the signal pending and **dooms** the carrier, and the stub leaves for good instead of returning into kernelet code |
| running a service | the same: the service completes, and the stub leaves for good |
| **running kernelet code** | the interrupt return hook or the [eviction sweep](#eviction) redirects the carrier to the exit stub |

## Stopping from outside

A carrier killed from outside is noticed through its lifeline, which Linux closes when the carrier's process exits. The operator kills a carrier, or the out-of-memory killer does, or the holder does it (`make -C poc probe`, at the end of this chapter): `kill(pid, SIGKILL)` on a carrier's process id. The carrier dies in Linux's exit path if the signal finds it in user mode, and Linux closes its descriptors, among them its lifeline; where Linux's exit path cannot reach it, the endovisor looks for the signal itself, as the end of this section shows. The lifeline's release is the endovisor's notice:

*Simplified from `endovisor/carrier.c`: `klet_carrier_lifeline_closed`.*

```c
void klet_carrier_lifeline_closed(struct klet_carrier *c)
{
	/* release what a carrier killed in user mode never detached: its stack, its empty address space */
	list_del_init(&c->link);
	live = !inst->dying;                         /* the sandbox was running when this carrier died */
	last = atomic_dec_and_test(&inst->nr_carriers);
	if (!live)
		klet_check_exited_locked(inst, &claim);  /* the last carrier of a dying sandbox: its exit is this caller's to run */
	if (live)
		klet_end(inst, KLET_END_KILLED, 0, KLET_KILLED_CARRIER_LOST);   /* a carrier's death is the sandbox's death */
	else if (claim)
		klet_sandbox_exited(inst);               // Release the spaces and stack pool, then wake readers.
	if (c->task == current) {                    /* undo its attachment, which only its own task may do */
		current->carrier_hooks = NULL;
		klet_sched_detach(c);
	}
	if (!c->pnotifier_on && c->task->carrier_hooks != &c->hooks)
		klet_carrier_put(c);                     /* the carrier's own reference; the lifeline file holds the other */
	else
		pr_warn("kernelet: carrier record released away from its task; kept\n");
}
```

*Simplified from `endovisor/sandbox.c`: `klet_end`.*

```c
void klet_end(struct klet_inst *inst, u32 how, s32 code, u32 reason)
{
	if (!inst->exit.how) {                       // The first end records the final exit reason.
		inst->exit.how = how;
		inst->exit.code = code;
		inst->exit.reason = reason;
	}
	first_mark = !inst->dying;                   /* a test-and-set under the lock */
	inst->dying = true;
	klet_check_exited_locked(inst, &claim);      /* no carrier left? then the sandbox has exited already */
	if (first_mark) {
		klet_kill_carriers(inst);                /* SIGKILL to every carrier, and every sleep of theirs ended */
		klet_evict_arm(inst);                    /* for whoever is inside kernelet code */
	}
	if (claim)
		klet_sandbox_exited(inst);
}
```

Any carrier's death while the sandbox is running ends it: a sandbox that had lost a virtual CPU would otherwise run on, with the others spinning on whatever locks the lost one held.

Every end of a sandbox goes through `klet_end`, which records why, marks it dying, kills every carrier and arms the sweep if carriers remain.
The exit record and `dying` are set under the same lock. Otherwise a peer could be evicted first and its lifeline closure could replace a successful poweroff with a carrier-loss report.
A virtual CPU left spinning in guest kernel code may never reach a service or return to user mode.
The [carrier scheduling contract](../endovisor/carrier-scheduling.md#eligible-interrupt-returns)
also requires the endovisor to check for a stop or fatal signal before a physical interrupt returns to guest code.

The last carrier's death makes the sandbox descriptor readable and wakes the holder waiting for its exit record. A holder that keeps the descriptor open can still read the size of the retained grant with [`KLET_GET_STATS`](the-endovisor-uapi.md#klet_get_stats).

A carrier killed in user mode before any mark never detaches, so its lifeline's release is where its records are freed and the sandbox is told to die. Such a carrier passes through the resume hook once more, since the signal counts as pending work, but the hook, finding no mark and (usually) no virtual interrupt pending, steps aside; Linux kills the task, and `klet_detach` never runs for it. (With a tick pending, the hook enters the kernelet, a service dooms the carrier, and it dies by the route of the next paragraph instead.) The lifeline's release frees what the detach would have: this is why the death notice, not the detach, is the place where a carrier's records are finally released, and, since the sandbox was running, where the rest of the sandbox is told to die.

A carrier's record is freed only when nothing can still reach it through its task. The record holds two references, the carrier's own, dropped here, and the lifeline file's, dropped when the file is released, and goes when both are gone. The carrier's own is dropped only if its task no longer points at the record: a lifeline released by some other task, through a copy of the descriptor, would leave the dying task's hooks pointer and preemption notifier aimed at freed memory, so such a record is kept instead, with a warning; the endovisor counts records made and freed at unload, and every test checks that none is left.

While the carrier runs kernel code, the endovisor must check for a pending fatal signal itself.
Every service body checks on the way back to the kernelet stack.
If it finds a fatal signal, it marks the sandbox dying, kills the other carriers and marks the caller **doomed**.
The stub then leaves through `klet_leave`.
This covers a carrier running a service or asleep in a killable wait in `vcpu_idle` or `vm_wait`.

A carrier that loops forever can avoid every service call.
At the [interrupt return to guest code](../endovisor/carrier-scheduling.md#eligible-interrupt-returns),
a pending fatal signal takes priority over rescheduling and virtual interrupt delivery.
The endovisor redirects the carrier to the exit stub. The carrier's death then ends the sandbox through its lifeline.

## Eviction

<div class="background">

**Linux: signals and kernel mode.** Linux acts on a signal, even `SIGKILL`, only when the task is about to return to user mode. A task that stays in kernel mode is never killed by a signal, however long it stays. Linux's own kernel code is written to come out: it sleeps in killable waits and passes voluntary preemption points. Code that Linux did not write does neither.

</div>

A carrier stuck in a `loop {}` may never return to user mode.
The endovisor needs a physical interrupt on the carrier's processor and a way to redirect the saved instruction pointer to the exit stub.
The interrupt return hook can redirect the carrier on any eligible return. The eviction sweep supplies a fallback interrupt if carriers remain.

The **eviction sweep** is one `hrtimer` per processor, pinned and hard, armed on every processor if a dying sandbox still has carriers, and re-armed every millisecond until no dying sandbox has a carrier left. Its callback checks four things about what it interrupted: that the task is a carrier of a dying kernelet, that the interrupted context is kernel mode, that the interrupted instruction lies inside the kernelet image's text, and that the carrier's service-call depth is zero. If all four hold, the sweep retires any active time slice grant and cancels its timer. It changes only one saved register, setting the instruction pointer to the address of an **exit stub**.

*Simplified from `endovisor/evict.c`: `klet_sweep`.*

```c
static enum hrtimer_restart klet_sweep(struct hrtimer *timer)
{
	struct pt_regs *regs = get_irq_regs();
	struct klet_inst *inst;
	struct klet_carrier *c;

	if (atomic_read(&klet_sweeping) == 0)           /* no dying sandbox has a carrier left */
		return HRTIMER_NORESTART;
	if (!regs || user_mode(regs) || !current->carrier_hooks)
		goto again;
	c = klet_current_carrier();
	inst = c->inst;
	if (!klet_in_image_text(inst, regs->ip) || !READ_ONCE(inst->dying))
		goto again;
	if (c->depth != 0 || c->evicted || c->state != KLET_RUNNING)
		goto again;

	klet_slice_end(c, KLET_SLICE_EXIT);
	c->evicted = true;
	regs->ip = (unsigned long)klet_exit_stub;    /* the only register the endovisor touches */
again:
	hrtimer_forward_now(timer, ns_to_ktime(KLET_SWEEP_INTERVAL_NS));
	return HRTIMER_RESTART;
}
```

The interrupt then returns to the stub instead of the loop. The stub realigns the stack pointer, because an interrupt can land between any two instructions, and leaves through the ordinary stack switch, never to come back:

*Simplified from `endovisor/switch.S` and `endovisor/carrier.c`: `klet_exit_stub`, `klet_evict_leave`.*

```asm
klet_exit_stub:
	cld
	andq	$-16, %rsp
	call	klet_evict_leave
	ud2                        /* never reached */
```

```c
void klet_evict_leave(void)
{
	struct klet_carrier *c = klet_current_carrier();
	c->evicted = true;
	for (;;)
		klet_leave(c, KLET_DEAD);   /* to the Linux stack; the hook there calls klet_carrier_die */
}
```

```mermaid
flowchart TB
    a["carrier in kernelet code<br/>loop {} at depth 0"] -- "timer interrupt" --> b["klet_sweep:<br/>dying? kernel mode? ip in the image? depth 0?"]
    b -- "all four" --> c["saved ip := klet_exit_stub"]
    c -- "interrupt returns" --> d["klet_exit_stub: realign,<br/>klet_evict_leave: klet_leave(DEAD)"]
    d --> e["the hook on the Linux stack:<br/>klet_carrier_die, SIGKILL"]
```

Why this is safe to do at an arbitrary instruction: at depth 0, in kernelet text, a carrier holds nothing of Linux's. It cannot hold a Linux lock, because kernelet code cannot call Linux. The kernelet's own half-finished state, its locks and its data, does not matter: the kernelet is dying, and no kernelet code runs afterwards. Kernelet code never masks hardware interrupts: the kernel proper is safe Rust, and vOSTD, the only code beneath it, has no interface that would; so there is no state in which the timer cannot land.

The sweep can interrupt only a carrier that is running.
If Linux switched the carrier out at the guest return check, the endovisor checks for a stop or fatal signal
again when Linux resumes it.
A carrier inside a service call is left alone by the depth test, and finishes the service; by then the `SIGKILL` the mark sent is pending on it, so the service body dooms it and the stub leaves for good, as the previous section said.

## The test

`make -C poc probe` boots one probe kernel three times and ends its sandbox a different way each time. The kernel, in `poc/kernels/probe/src/lib.rs`, has a handler for system call number 1000 that is `loop {}`. In the first boot the holder waits a second and then sends `SIGKILL` to the carrier of virtual CPU 0, which is spinning in kernelet code; the log shows the endovisor detecting the signal and evicting the carrier, its lifeline closing and ending the sandbox, and the module unloading with its reference count at zero. In the second boot the tenant runs under a seccomp filter that kills on its endless system call, and the sandbox ends by that signal. In the third boot the holder requests `KLET_KILL`. The interrupt return hook may evict the last carrier before the sweep is armed. The test checks the eviction, exit reason, holder status and resource cleanup whichever path wins.


The same test exercises [exception handling](into-user-mode-and-back.md#coming-back-by-an-exception) that the hundred-line kernel never reaches: a [demand-paging fault](tenant-memory-on-linux-page-tables.md#faults), an illegal instruction (`ud2`, twice, to check that the signal drain restores the ignored disposition), a breakpoint (`int3`) and a privileged instruction (`hlt`), the last two being exceptions Linux reports with `SI_KERNEL`; the kernel proper steps past the three instructions, and the test reads the carrier's signal dispositions back and checks that everything but `SIGKILL` and `SIGSTOP` is ignored. The tenant also asks for a 2 GiB write, which the kernel proper refuses for want of memory rather than letting the host warn.

The memory test `make -C poc mem-kill` kills a virtual CPU's carrier while its sibling is taking page faults in the same address space, and checks that the whole sandbox ends cleanly, with the module's reference count at zero.

The same memory test checks that Linux [discards ignored signals](into-user-mode-and-back.md#coming-back-by-an-exception) before they reach the carrier's queue. It sends the carrier `SIGTERM` and `SIGUSR1`, then two thousand rounds of `SIGQUIT`, `SIGABRT`, `SIGTSTP`, `SIGTTIN` and `SIGTTOU`. It checks that the carrier survives and that none of the signals reached its queue.

Two more boots of `mem-kill` kill the carrier where Linux by itself would never act on the signal: once while it is idle in `vcpu_idle` with nothing to run, and once while it runs a kernel task that loops and calls no service. The log must show the sandbox ending within a bounded time after the kill, the endovisor's counter saying which path caught it, no stall report from Linux, and a clean unload.

In `make -C poc sched-stop`, one vCPU requests a normal shutdown of the entire sandbox while another spins with a preemption guard and virtual IRQs masked. The holder must read a normal exit with code zero.

<div class="recap">

**Recap.** A stop request or the death of a carrier marks the sandbox dying. The interrupt return hook or eviction sweep can redirect a carrier running guest kernel code to the exit stub. After the last carrier exits, the endovisor tears down the tenant address spaces and stack pool. Once the sandbox has exited and the last file reference is gone, it releases the entire grant, including the guest heap.

</div>
