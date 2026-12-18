// SPDX-License-Identifier: GPL-2.0
// The watch timer supplies the guest clock.

#include <linux/hrtimer.h>
#include <linux/kernel.h>
#include <linux/kernelet.h>
#include <linux/percpu.h>
#include <linux/preempt.h>
#include <linux/sched.h>
#include <linux/smp.h>

#include <asm/irq_regs.h>
#include <asm/ptrace.h>

#include "kernelet.h"

static DEFINE_PER_CPU(struct hrtimer, klet_watch_timer);
static bool klet_watch_ready;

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
	    READ_ONCE(inst->dying))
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
