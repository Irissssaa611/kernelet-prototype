// SPDX-License-Identifier: GPL-2.0
// The watch timer supplies the guest clock.
// The IRQ return hook handles scheduling, termination and virtual interrupts.

#include <linux/hrtimer.h>
#include <linux/kernel.h>
#include <linux/kernelet.h>
#include <linux/percpu.h>
#include <linux/preempt.h>
#include <linux/sched.h>
#include <linux/sched/signal.h>
#include <linux/smp.h>

#include <asm/irq_regs.h>
#include <asm/ptrace.h>

#include "kernelet.h"

static DEFINE_PER_CPU(struct hrtimer, klet_watch_timer);
static bool klet_watch_ready;

/*
 * Points the interrupted instruction pointer at the image's virtual-interrupt
 * stub, if the kernelet can take an interrupt right now.
 *
 * `irq_off` is set here rather than by the stub, so that a second redirect cannot
 * happen before the stub has taken the interrupted instruction pointer onto the
 * task's stack. That is exactly what hardware does to IF, and the stub clears it at
 * the end, as `iret` would.
 */
static void klet_virq_redirect(struct klet_carrier *c, struct pt_regs *regs)
{
	u64 limit;

	/*
	 * The upcall is pushed onto whichever kernelet stack the current OSTD task
	 * is on, which vOSTD publishes. Leave Linux its own reserve on that stack —
	 * a hard interrupt can land there too — plus room for the upcall itself.
	 */
	limit = READ_ONCE(c->vrec.stack_limit);
	if (!limit || regs->sp < limit ||
	    regs->sp - limit < KLET_UPCALL_HEADROOM)
		return;

	WRITE_ONCE(c->vrec.virq_ip, regs->ip);
	/* Order: mask first, then divert, so the stub always sees it masked. */
	WRITE_ONCE(c->vrec.irq_off, KLET_IRQ_EXPLICIT);
	regs->ip = (unsigned long)c->inst->entry->virq_entry;
	atomic_inc(&c->inst->n.virqs);
}

// Linux has finished the outermost interrupt with IRQs still disabled.
// Only a guest frame qualifies for the additional scheduling point.
// Linux rechecks this frame after every call to `preempt_schedule_irq()`.
bool klet_on_kernel_return(struct pt_regs *regs)
{
	struct klet_carrier *c = klet_current_carrier();
	bool fatal;

	if (c->task != current || !klet_in_kernelet(c) ||
	    !klet_in_image_text(c->inst, regs->ip))
		return false;

	fatal = fatal_signal_pending(current);
	if (READ_ONCE(c->inst->dying) || READ_ONCE(c->inst->stopped)) {
		// The sweep may have missed a carrier that was off CPU.
		c->evicted = true;
		atomic_inc(&c->inst->n.evictions);
		regs->ip = (unsigned long)klet_exit_stub;
		return false;
	}
	if (fatal) {
		c->evicted = true;
		c->doomed = true;
		c->killed_in = "kernelet code";
		atomic_inc(&c->inst->n.kills_in_kernelet);
		regs->ip = (unsigned long)klet_exit_stub;
		return false;
	}

	if (read_thread_flags() & (_TIF_NEED_RESCHED | _TIF_NEED_RESCHED_LAZY)) {
		atomic_inc(&c->inst->n.return_rescheds);
		return true;
	}

	// Only vOSTD consumes pending events. A masked IRQ or a short
	// stack leaves them pending for a later return or unmask.
	if (atomic_read(&c->vrec.pending) && !klet_irq_off(c))
		klet_virq_redirect(c, regs);
	return true;
}

static enum hrtimer_restart klet_watch_fn(struct hrtimer *timer)
{
	struct pt_regs *regs = get_irq_regs();
	struct klet_inst *inst;
	struct klet_carrier *c;

	if (!current->carrier_hooks)
		return HRTIMER_NORESTART;
	c = klet_current_carrier();
	inst = c->inst;
	if (c->task != current || c->state == KLET_DEAD ||
	    READ_ONCE(inst->dying) || READ_ONCE(inst->stopped))
		return HRTIMER_NORESTART;

	// The bit wakes the guest. The counters retain coalesced samples.
	atomic_inc(&inst->n.ticks);
	if (regs && user_mode(regs) && READ_ONCE(c->user_live))
		atomic64_inc(&c->vrec.user_ticks);
	else
		atomic64_inc(&c->vrec.kernel_ticks);
	klet_virq_raise(c, KLET_VIRQ_TICK);

	hrtimer_forward_now(timer, ns_to_ktime(KLET_WATCH_INTERVAL_NS));
	return HRTIMER_RESTART;
}

/*
 * Arms this processor's watch timer if it is not already running. Called when a
 * carrier starts and from its preempt notifier's sched_in, which together cover
 * every way a carrier can come to be on a processor: a wake-up, a migration, and
 * resuming after Linux preempted it inside kernelet code.
 */
void klet_watch_arm(void)
{
	struct hrtimer *timer;

	if (!klet_watch_ready)
		return;

	timer = get_cpu_ptr(&klet_watch_timer);
	if (!hrtimer_active(timer)) {
		hrtimer_start(timer, ns_to_ktime(KLET_WATCH_INTERVAL_NS),
			      HRTIMER_MODE_REL_PINNED_HARD);
	}
	put_cpu_ptr(&klet_watch_timer);
}

void klet_watch_init(void)
{
	int cpu;

	for_each_possible_cpu(cpu)
	{
		struct hrtimer *timer = per_cpu_ptr(&klet_watch_timer, cpu);

		hrtimer_setup(timer, klet_watch_fn, CLOCK_MONOTONIC,
			      HRTIMER_MODE_REL_HARD);
	}
	klet_watch_ready = true;
}

/*
 * hrtimer_cancel() waits for a running callback, so after this no callback is
 * running or will start, which is what makes it safe for the module's text to go
 * away next.
 */
void klet_watch_exit(void)
{
	int cpu;

	klet_watch_ready = false;
	for_each_possible_cpu(cpu)
		hrtimer_cancel(per_cpu_ptr(&klet_watch_timer, cpu));
}
