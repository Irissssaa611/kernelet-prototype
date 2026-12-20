# Into user mode and back

Everything is now in place for the hundred-line kernel to run its program. The task enters `UserMode::loop_with_until`. Each iteration uses the `user_run` service to enter user mode. This chapter follows that call out of the kernelet, through Linux, into user mode, and back in again on the program's first system call. At the end the kernel prints *Hello, world*.

## Leaving: the `user_run` service

vOSTD shares the implementation of `UserMode::loop_with_until` with OSTD. The architecture-specific `UserContext::run` calls the endovisor and records the return reason. It copies FS and GS between the virtual CPU and the context unless the carrier still holds the live bases. The loop passes system calls, exceptions and pending kernel events to the kernel proper's callback. A callback that returns `true` ends the loop.

Before each entry into user mode, vOSTD checks for a pending scheduling request. This covers both a timer interrupt in a CPU-bound application and a request raised during a system call. The check comes before `pre_user_run` so the task that resumes can restore its own user state.

`user_run` returns `0` for a system call and `1` for an exception.
A virtual interrupt that interrupted guest user execution returns `2`.
An event pending before guest execution begins returns `3`.
vOSTD uses this distinction to charge timer ticks to the appropriate privilege level.

The endovisor reads and writes one `RawUserContext`.
It contains the eighteen registers introduced in [The first kernel we will run](../introduction/the-first-kernel-we-will-run.md), followed by the trap number, error code, fault address, FS and GS bases and selectors, and the user protection-key register (PKRU).

The guest jumps to `klet_user_run` with a pointer to the context in RDI and a continuation address in RSI. The assembly saves the continuation and six callee-saved registers on the guest stack, then calls a short C helper. If the carrier still has a [time slice extension](../endovisor/carrier-scheduling.md#grant-lifetime), the helper gives it back before publishing the transition to user mode. It then checks for pending interrupts.

*Simplified from `endovisor/carrier.c`, function `klet_prepare_user`.*

```c
void *klet_prepare_user(struct klet_user_ctx *ctx, void *coro_sp)
{
	struct klet_carrier *c = klet_current_carrier();

	if (unlikely(READ_ONCE(c->slice_deadline_ns)))
		klet_svc_slice_yield(c->slice_id);
	c->ctx = ctx;
	WRITE_ONCE(c->state, KLET_USER);
	barrier();
	if (atomic_read(&c->vrec.pending)) {
		WRITE_ONCE(c->state, KLET_RUNNING);
		return NULL;
	}

	c->coro_sp = coro_sp;
	return c->linux_sp;
}
```

The compiler barrier keeps the state update ahead of the pending check for a local interrupt.
A remote sender posts the interrupt and requests a Linux resume pass even if it still sees the carrier in guest code.
Linux clears `TIF_NOTIFY_RESUME` before running the resume hook.
An interrupt posted after the hook checks for work therefore requests another pass.

If an interrupt is pending, the assembly jumps straight back to the guest with reason 3. Otherwise it restores the Linux stack and returns to the hook that entered the guest. The first entry comes from the resume hook on the way out of the [exec that created the carrier](carriers.md#a-carrier-is-born-by-fork-and-exec). On later entries either hook may be the caller.

## Putting the registers where Linux will find them

Whoever `klet_enter` returns into now has one job: copy the context into the carrier's `pt_regs`, so that when Linux returns to user mode, it returns to the tenant's program.

*Simplified from `endovisor/carrier.c`: `klet_install_user_context`.*

```c
static void klet_install_user_context(struct klet_carrier *c, struct pt_regs *regs,
				      const struct klet_syscall_tls *saved)
{
	struct klet_user_ctx *x = c->ctx;

	if (!klet_install_guest_tls(c, saved))
		return;        /* invalid TLS becomes a guest exception */
	regs->ax = x->rax; regs->bx = x->rbx; regs->cx = x->rcx; regs->dx = x->rdx;
	regs->si = x->rsi; regs->di = x->rdi; regs->bp = x->rbp; regs->sp = x->rsp;
	regs->r8 = x->r8;  /* ... through r15 ... */
	regs->ip = x->rip;
	regs->flags = (x->rflags & KLET_RFLAGS_USER) | X86_EFLAGS_IF | X86_EFLAGS_FIXED;
	regs->cs = __USER_CS;
	regs->ss = __USER_DS;
	regs->orig_ax = -1;      /* no system call in progress: Linux must not try to restart one */
}
```

Three details keep this safe. The flags are sanitized: the interrupt-enable bit is forced on and the privilege-level bits are cleared, so a tenant cannot talk its kernel into giving it a program that runs with interrupts off. The code and stack segment selectors are fixed to Linux's user segments. And `orig_ax`, Linux's record of which system call is in progress, is set to -1, which switches off Linux's system-call restart logic; restarting is the kernel proper's business.

The first trip needs nothing special. The carrier arrived by a system call, so the registers Linux will restore are the `pt_regs` of that call, and the resume hook overwrites them as it will on every later trip; the registers the exec had prepared for the carrier's own program, which does not exist, are simply never used.

## Coming back by a system call

The tenant runs, and executes `syscall`. Linux saves its registers in `pt_regs`, finds the task's hooks, and calls the syscall hook:

*Simplified from `endovisor/carrier.c`: `klet_on_syscall_slow`, `klet_regs_to_ctx`.*

```c
static bool klet_on_syscall_slow(struct pt_regs *regs)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_syscall_tls saved;

	if (c->state != KLET_USER || !c->ctx)
		return false;                           /* not a carrier in user mode: not ours */
	if (regs->cs != __USER_CS || in_compat_syscall()) {
		/* a 32-bit entry instruction: report roughly what a machine would raise, a #GP (general-protection fault) */
		c->exc_trap = X86_TRAP_GP; c->exc_pending = true;
		set_thread_flag(TIF_NOTIFY_RESUME);
		return true;
	}

	klet_regs_to_ctx(c, regs, regs->orig_ax, &saved);
	c->user_live = false;                       /* the context is now the authority on the registers */
	regs->orig_ax = -1;
	klet_enter(c, KLET_RUN_SYSCALL);            /* run the kernelet: user_run returns 0 there */

	/* ... the kernelet handled the call and called user_run again ... */
	if (c->state == KLET_USER) {
		klet_space_adopt(c, c->vrec.space);     /* the right address space: built with tenant memory */
		klet_install_user_context(c, regs, &saved); /* its new registers */
		c->user_live = true;                    /* from here on pt_regs is the authority, until the next hook */
	} else {
		klet_carrier_die(c);                    /* the kernelet stopped instead */
	}
	return true;                                /* Linux: do not dispatch this call */
}

static void klet_regs_to_ctx(struct klet_carrier *c, struct pt_regs *regs,
			     unsigned long rax, struct klet_syscall_tls *saved)
{
	// Read hardware TLS into the context and, if requested, the hook snapshot.
	x->rax = rax;
	x->rbx = regs->bx; /* ... every register ... */ x->rip = regs->ip; x->rflags = regs->flags;
	x->trap_num = 0; x->error_code = 0; x->fault_addr = 0;
}
```

The hook calls `klet_resume_user` through `klet_enter`. The assembly saves the Linux stack and jumps to the guest continuation with 0 in AX. The loop invokes its callback with `UserSyscall`. When the callback returns `false`, the loop prepares the next entry into user mode. The guest jumps to `klet_user_run`, which restores the Linux stack and returns to this invocation of the hook. The hook installs the result and returns `true`, so Linux skips its own syscall table.

The kernel proper sees exactly the registers it would see on a machine. The `syscall` instruction itself overwrites two registers on the way in: it puts the return address in `rcx` and the flags in `r11`. `pt_regs` holds them as the instruction left them, and the call number is in `orig_ax`, where Linux's entry code put it.

```mermaid
sequenceDiagram
    participant U as tenant
    participant L as Linux
    participant E as endovisor
    participant K as kernelet
    U->>L: syscall
    L->>E: hooks->on_syscall(regs)
    E->>E: pt_regs -> ctx
    E->>K: klet_enter
    Note over K: user_run returns 0
    K->>K: handle_syscall
    K->>E: user_run again
    E->>E: ctx -> pt_regs
    E->>L: true: skip the table
    L->>U: return to user mode
```

The task that returns to user mode can differ from the one that issued the syscall. The hook copies the incoming registers into the outgoing task's own context before the guest can schedule. On return it installs the selected task's context in the carrier's `pt_regs`. A blocked task therefore keeps its registers even if it resumes on a different carrier. The scheduler never needs a pointer into a Linux stack.

A guest thread uses the x86 FS base for thread-local storage and may also set its GS base.
The raw context pairs `fs_base` and `gs_base` with their selectors, `fsindex` and `gsindex`.
When loading a user context, the endovisor validates its selectors and bases before installing the selected thread's TLS and PKRU.
If the same thread returns with its bases still live, the carrier can reuse them directly.
On a fault, interrupt or full syscall entry, it reads the live hardware values back into the thread’s context.
This captures changes made directly by userspace with `WRFSBASE` or `WRGSBASE`.
The endovisor restores the carrier's PKRU before running guest kernel code.

With FSGSBASE and null selectors on both sides, Linux preserves the user bases across scheduling.
The carrier can leave those bases installed and compare them with the next thread's values on return.
It saves its own TLS before the first installation and restores it on detach or when leaving this fast path.
Without FSGSBASE or with nonzero selectors, it restores its own TLS on every event.

On an ordinary 64-bit syscall with null selectors and matching PKRU, the carrier can keep the FS and GS bases live.
This requires FSGSBASE, an active scheduling notifier, no host tracing and a guest that advertises `KLET_BOOT_DEFER_TLS`.
A guest access to either base imports both through the `tls_base` service with virtual interrupts masked.
A guest task switch also imports the pair before replacing it.
If Linux schedules the carrier out first, the notifier captures the pair in carrier-private storage.
On return the carrier restores a captured pair or installs the selected guest context if the guest imported the bases.
When neither happened, it can return without reading either base.

The full syscall hook keeps the entry snapshot on its Linux stack.
If the user bases remained installed and Linux did not switch the carrier out, the endovisor can compare that snapshot with the selected thread's TLS without another hardware read.
It still validates the selected context even when the guest changes threads.
The resume hook has no such snapshot and reads the hardware again.

Linux's inactive user GS helper keeps the host kernel's per-CPU GS available throughout the exchange.

## Coming back by an exception

A tenant's fault must reach the kernel proper as a callback with `UserException`, with the trap number and, for a page fault, the address. A tenant's instruction can fault: divide by zero, an illegal instruction, a touch of an address with no mapping. On a machine, OSTD's trap handler would fill those in from the hardware.

<div class="background">

**Linux: exceptions become signals.** When a user instruction faults, Linux's exception handler records the trap number, error code and address in the task's thread structure, queues a **signal** on the task (`SIGSEGV`, `SIGILL`, `SIGFPE`, and so on) with [`force_sig()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/signal.c#L1666), and heads for user mode. For a fault, Linux's handlers queue the signal with [`force_sig_fault()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/signal.c#L1733), whose `si_code` says what kind of fault it was.

Signals are acted on in the exit loop: Linux either kills or stops the task or arranges for a handler in the program to run. Two signals cannot be caught or blocked: `SIGKILL` and `SIGSTOP`.

</div>

The endovisor takes the signals off the queue itself, in the resume hook, which runs at the top of that loop before Linux delivers anything:

*Simplified from `endovisor/carrier.c`: `klet_drain_signals`.*

```c
static bool klet_drain_signals(struct klet_carrier *c)
{
	sigset_t mask = current->blocked;
	sigaddset(&mask, SIGKILL);                  /* the two signals nobody may take are left in the queue, */
	sigaddset(&mask, SIGSTOP);
	/* ... and so is any signal Linux has made fatal and immutable (SA_IMMUTABLE): a seccomp kill's SIGSYS */

	spin_lock_irq(&current->sighand->siglock);
	while ((signr = dequeue_signal(&mask, &info, &type)) != 0) {
		spin_unlock_irq(&current->sighand->siglock);
		if (!sig_kernel_only(signr))            /* Linux forced it, un-ignoring it on the way: ignore it again */
			kernel_sigaction(signr, SIG_IGN);   /* (which takes the lock itself) */
		if (klet_is_fault_signal(signr, info.si_code) && !exception) {   /* raised by a trap handler for this task's own fault */
			c->exc_trap = current->thread.trap_nr;
			c->exc_error = current->thread.error_code;
			c->exc_addr = (unsigned long)info.si_addr;
			c->exc_pending = true;
			exception = true;
		}
		/* anything else Linux forced (a seccomp trap's SIGSYS) is dropped */
		spin_lock_irq(&current->sighand->siglock);
	}
	spin_unlock_irq(&current->sighand->siglock);
	return exception;
}
```

A fault signal is recognized by its number and its `si_code` together. The number is one of `SIGSEGV`, `SIGBUS`, `SIGILL`, `SIGFPE` and `SIGTRAP`, and the code is one a trap handler uses: positive, and below `SI_KERNEL`, the code Linux puts on signals it sends on its own account. Four more signals are accepted with `SI_KERNEL`, because some of x86's trap handlers have no finer code to give and send `SI_KERNEL` themselves ([`arch/x86/kernel/traps.c`](https://elixir.bootlin.com/linux/v6.12/source/arch/x86/kernel/traps.c)): `SIGSEGV` for a general-protection fault, an invalid task-state segment, an overflow trap (`int 4`), a bounds-check fault from 32-bit code, and the fault a processor raises on a disabled extended-state feature; `SIGBUS` for a segment-not-present and a stack fault; `SIGTRAP` for a breakpoint (`int3`); and `SIGFPE` for the coprocessor segment overrun that no current processor raises. In the extended-state case the trap number Linux left in the thread structure is stale, and the kernel proper sees whatever the last exception was. No process can forge that code, since `kill` sends `SI_USER`.

Every other signal the drain finds is discarded, with one exception left for Linux. A signal sent by a process is dropped: on the host side that is a process allowed to signal the carrier, since a tenant's `kill` is a system call and the syscall hook takes those. So is a signal Linux sends for a reason of its own, once a fault has reset its action. One kind is left alone: a signal Linux has made fatal and marked immutable, which is what a seccomp filter's *kill* action does to its `SIGSYS`; the drain leaves it in the queue, Linux delivers it on the same pass, and the carrier's death ends the sandbox.

`SIGKILL` and `SIGSTOP` are left in the queue. The first is how the operator and the endovisor end a carrier, and Linux acts on it in the same loop. The second takes effect at the carrier's next return to user mode, where Linux stops it as it stops any task; a stopped carrier is a stopped virtual CPU until `SIGCONT`, and a virtual CPU that does not return to user mode, because it is idle or runs only kernel tasks, keeps running with the stop pending.

Most signals never reach the queue at all, and that is arranged earlier. The [binary-format handler](carriers.md#a-carrier-is-born-by-fork-and-exec) sets every signal but `SIGKILL` and `SIGSTOP`, which cannot be, to be *ignored*, and clears the signal mask, in every carrier, since each arrives by an exec of its own. An ignored signal is discarded the moment it is sent, so an operator's `SIGTERM`, `SIGQUIT` or `SIGTSTP` to a carrier does nothing.

The drain alone would not do, for two reasons. A signal whose default action is to end the task without a core dump, `SIGTERM`, `SIGINT`, `SIGPIPE` and their kind, is fatal at the moment it is sent: the sender sees that nothing will catch it and turns it into a `SIGKILL` on the spot ([`complete_signal()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/signal.c#L994)), before any drain. And the drain runs at the top of one pass of the exit loop, while Linux delivers signals later in the same pass if one was pending when the pass began, so a `SIGQUIT` that arrived between the two would dump core and end the carrier.

The fault signals are ignored too, and still arrive. Linux sends a fault with `force_sig_info_to_task()`, which first sets an ignored signal back to its default action, so the signal is queued and the drain sees it. The drain then ignores it again, so that the next fault is forced the same way and a `SIGSEGV` a process sends in between is discarded.

The resume hook brings the exception into the kernelet:

*Simplified from `endovisor/carrier.c`: `klet_on_resume`.*

```c
static void klet_on_resume(struct pt_regs *regs)
{
	struct klet_carrier *c = klet_current_carrier();

	for (;;) {
		if (c->state == KLET_DEAD || c->inst->dying) {
			klet_carrier_die(c);                                 /* stopping a kernelet, later */
			return;
		}
		if (c->state == KLET_NEW) {                              // On return from `exec`, wait for the sandbox to start, then enter.
			if (!klet_vcpu_await(c)) { klet_carrier_die(c); return; }
			klet_enter(c, KLET_RUN_KERNEL_EVENT);
			continue;
		}
		if (c->state == KLET_USER && !c->exc_pending && klet_drain_signals(c) && c->user_live) {
			klet_regs_snapshot(c, regs);                         /* the faulting registers, into ctx */
			c->user_live = false;                                /* ctx is the authority again */
		}
		if (c->exc_pending) {                                    /* from a signal, or from the endovisor's own fault handler, later */
			c->exc_pending = false;
			if (c->state == KLET_USER && c->user_live) {
				klet_regs_snapshot(c, regs);                     /* same: ctx must hold the registers of the faulting instruction */
				c->user_live = false;
			}
			klet_ctx_set_exception(c);                           /* trap, error code, address -> ctx */
			klet_enter(c, KLET_RUN_EXCEPTION);                   /* user_run returns 1 */
			continue;
		}
		if (atomic_read(&c->vrec.pending)) {                     /* a virtual interrupt: the next chapter but one */
			bool from_user = c->state == KLET_USER && c->user_live;
			if (from_user) {
				klet_regs_snapshot(c, regs);                     /* the interrupted registers, into ctx */
				c->user_live = false;
			}
			klet_enter(c, from_user ? KLET_RUN_USER_EVENT : KLET_RUN_KERNEL_EVENT);
			continue;
		}
		if (c->state == KLET_USER && c->user_live)               /* nothing for the kernelet, and the tenant's registers */
			return;                                              /* are live in pt_regs: work of Linux's own brought us here */
		/* KLET_USER with a context the kernelet has just handed over: it wants user mode */
		klet_space_adopt(c, c->vrec.space);
		klet_install_user_context(c, regs, NULL);
		return;
	}
}
```

The loop shape matters: each `klet_enter` returns when the kernelet calls `user_run` again, and the hook then goes around once more to see whether anything else is pending before it finally applies the registers and returns to Linux.

Before an exception is reported, by either route, the hook copies the current `pt_regs` into the context, so that the kernel proper sees the faulting instruction's registers. The copy, `klet_regs_snapshot`, is needed because the context still holds the registers of the previous trip. `user_live` says which of the two copies is the authority: it is set when the context is applied to `pt_regs`, and cleared when `pt_regs` is copied back into the context, by the syscall hook or by a snapshot; so the snapshot is taken exactly once per trip, and never over registers the kernelet has already seen.

The same flag keeps the hook from rewinding a tenant when it runs for Linux's own work. The exit loop runs the hook for work of Linux's own as well, a reschedule, a signal the drain dropped, a stop and a continue, and then nothing is pending for the kernelet and the registers in `pt_regs` are the tenant's live ones. Applying the context over them would send the tenant back to the return of its last system call, a rewind of everything it had done since, so the hook leaves them alone and returns. The hook therefore runs for every kind of exit work, not only the kernelet's, and is written to find nothing of its own to do.

One of the memory tests, `make -C poc mem-kill`, runs a tenant that keeps a count in a register and the same count in memory and reports the first moment they part, while it is preempted, signaled, and stopped and continued.

Page faults on tenant memory take a shorter path through the endovisor's own fault handler, which sets `exc_pending` directly, as the chapter on tenant memory shows. What the kernel proper sees is the same in both cases: the callback receives `UserException`, with a `CpuException::PageFault` carrying the address.

## Hello, world

`make -C poc hello` boots Linux in QEMU, loads the module, runs the holder, and writes the serial log to `.build/serial-hello.log`. This excerpt omits unrelated Linux messages, the interface self-test and the counters printed at unload.

```
INIT: loading endovisor.ko klet_test_hooks=1
endovisor: loading out-of-tree module taints kernel.
kernelet: endovisor loaded: /dev/endovisor, interface version 0, fpu area 2432 B, tsc 2993050 kHz, TEST HOOK on
INIT: running /tests/10-hello
RUN-TEST: running /holder register hello /hello.image
kernelet: PIE image loaded: 159744 bytes, 143360 shared, 16384 private per instance, 544 relative relocations
kernelet: kind 0 "hello" registered: an image of 215928 bytes, PIE text offsets [0x0, 0x15c80), 143360 bytes shared
holder: kind 0 registered: hello from /hello.image
RUN-TEST: /holder register hello /hello.image exited 0
RUN-TEST: running /holder run -c /sys/fs/cgroup/sandbox --console /hello.console --log /hello.log hello 1
kernelet: sandbox 0 created: kind 0 "hello", 1 vcpu(s), memory 4096 KiB (max 65536 KiB), max_tasks 256, cmdline ""
holder: sandbox 0 created: kind hello, 1 vcpu(s), cmdline ""
kernelet: sandbox 0: vcpu 0 carrier (pid 64) arrived as kernelet/0/0: address space emptied, every signal ignored, dumpable 1 -> 0
kernelet: sandbox 0: PIE mapping [0xffffb0c2c0351000, 0xffffb0c2c0378000), shared 143360 bytes, private 16384 bytes
kernelet: sandbox 0 prepared: kind "hello" loaded as its instance (16384 bytes of private data), grant 4096 KiB, charged to its control group
kernelet: sandbox 0: every virtual CPU's carrier has arrived (1); booting the kernelet
kernelet: service stub: 16 cycles through the stack switch, 1 for the service body alone (least of 7 rounds of 2000, rdtsc, interrupts off)
kernelet: space 1 created: root 0xf4c000, area [0x10000, 0x7ffffffff000), its own inode, mm owner a task
kernelet: stopped, exit code 0
kernelet: arming the eviction sweep every 1000 us on 2 cpu(s)
kernelet: sandbox 0: vcpu 0 carrier (pid 64) dying
kernelet: sandbox 0: vcpu 0 carrier (pid 64) lifeline closed, the last one
kernelet: sandbox 0 is gone: 9 heap block(s) the kernelet still held freed (33504 bytes), 2 kernelet stack(s) returned to vmalloc (1 still in use)
kernelet: sandbox 0 exited: the kernel proper powered off, exit code 0
holder: sandbox 0 at its end: state 5 (exited), 1 vcpu(s), 4096 KiB granted, 14024 service call(s), 0 virtual interrupt(s), 0 line(s) dropped
holder: sandbox 0 at its end: vcpu 0 pid 64 state 3 (gone), ran 6 ms, waited 0 ms runnable
kernelet: sandbox 0 destroyed
holder: sandbox 0 exited: the kernel proper powered off, exit code 0
holder: no carrier left (module references: 0)
RUN-TEST: /holder run -c /sys/fs/cgroup/sandbox --console /hello.console --log /hello.log hello 1 exited 0
RUN-TEST: /hello.console: Hello, world
RUN-TEST: /hello.console:
RUN-TEST: /hello.console: 2 line(s)
RUN-TEST: /hello.log: vOSTD up: grant 4096 KiB, linear map 0xffff954e00000000, 1 vCPU(s), tsc 2993050 kHz, fpu area 2432 B
RUN-TEST: /hello.log: vOSTD: heap: a 64-byte allocation and its free, 500 cycles the pair (least of 7 rounds of 1000, rdtsc)
RUN-TEST: /hello.log: 2 line(s)
RUN-TEST: done
INIT: /tests/10-hello exited 0
INIT: unloading endovisor
kernelet: endovisor unloaded
INIT: unloaded endovisor
INIT: done
```

The log follows one sandbox from registration to destruction. The holder [registers the image](the-endovisor-uapi.md#the-image-format-and-its-requirements) as a kind. The endovisor validates its PIE layout and retains its shared pages. The holder then creates the sandbox with a console file and a log file and [starts its one carrier](carriers.md#a-carrier-is-born-by-fork-and-exec) by fork and exec.

When the first carrier arrives, the endovisor maps the shared code with private relocated data and [allocates the grant](the-kernelet-abi.md#the-grant-and-the-direct-map).
It passes the displacement of the [vCPU record pointer](tasks-and-virtual-cpus.md#the-virtual-cpu-record) in `BootArgs.gs_vrec`.
With the only carrier ready, the endovisor boots the kernelet.
The kernelet times a heap allocation and its free on entry, then a service call that does nothing at its first log line. [What it costs](what-it-costs.md#the-crossing) explains the measurements.

The kernel proper creates its address space. The program's `write` arrives by the syscall hook and the kernel proper prints the message through `console_write` to the console file, followed by the message's own newline as an empty line. Its `exit` becomes the `stop` service, which arms the sweep that takes a processor back from a virtual CPU left spinning. The carrier dies and its lifeline closes. The last release returns what the kernelet held, including the stack the stopping carrier was still standing on. The holder reads the sandbox's statistics and closes its descriptor, releasing the remaining resources. The test prints the two files and the module unloads when its reference count reaches zero.

The build checks that the console file holds the greeting, that the serial log has the exit code, a clean unload, and no Linux error report.

<div class="recap">

**Recap.** The user-mode loop invokes `user_run`, which records the context, marks the carrier as in user mode, and switches to the Linux stack inside whatever hook last entered the kernelet. That hook copies the context into `pt_regs` and returns, and Linux returns to user mode. A system call brings the carrier back through the syscall hook, which copies `pt_regs` into the context and enters the kernelet, where `user_run` returns 0. An exception becomes a signal, which the resume hook takes off the queue before Linux delivers it and reports as `user_run` returning 1. The hundred-line kernel now prints its greeting.

</div>
