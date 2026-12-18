// SPDX-License-Identifier: GPL-2.0
// Schedule, terminate or deliver a virtual interrupt on return to guest code.

#include <linux/sched/signal.h>
#include <asm/ptrace.h>

#include "kernelet.h"

static bool klet_can_redirect(struct klet_carrier *c, struct pt_regs *regs);
static void klet_virq_redirect(struct klet_carrier *c, struct pt_regs *regs);

// Linux has finished the outermost interrupt with IRQs still disabled.
// Only a guest frame qualifies for the additional scheduling point.
// Linux rechecks this frame after every call to `preempt_schedule_irq()`.
enum kernelet_irq_action klet_on_kernel_return(struct pt_regs *regs,
					       unsigned long deny_mask)
{
	struct klet_carrier *c = klet_current_carrier();
	bool fatal, redirect;

	if (c->task != current || !klet_in_kernelet(c) ||
	    !klet_in_image_text(c->inst, regs->ip))
		return KERNELET_IRQ_HOST;

	// Teardown publishes `dying` before sending `SIGKILL`. Check it last
	// so that a kill sent by the sandbox itself counts as an eviction.
	fatal = fatal_signal_pending(current);
	if (READ_ONCE(c->inst->dying)) {
		atomic_inc(&c->inst->n.evictions);
		goto terminate;
	}
	if (fatal) {
		c->doomed = true;
		c->killed_in = "kernelet code";
		atomic_inc(&c->inst->n.kills_in_kernelet);
		goto terminate;
	}

	redirect = klet_can_redirect(c, regs);
	if (klet_update_slice_and_check_resched(c, deny_mask, redirect)) {
		atomic_inc(&c->inst->n.return_rescheds);
		return KERNELET_IRQ_SCHEDULE;
	}

	// Only vOSTD consumes pending events. A masked IRQ or a short
	// stack leaves them pending for a later return or unmask.
	if (redirect)
		klet_virq_redirect(c, regs);
	return KERNELET_IRQ_RESUME;

terminate:
	klet_slice_end(c, KLET_SLICE_EXIT);
	c->evicted = true;
	regs->ip = (unsigned long)klet_exit_stub;
	return KERNELET_IRQ_HOST;
}

static bool klet_can_redirect(struct klet_carrier *c, struct pt_regs *regs)
{
	u64 limit, left;

	if (!atomic_read(&c->vrec.pending) || klet_irq_off(c))
		return false;
	limit = READ_ONCE(c->vrec.stack_limit);
	if (!limit || regs->sp < limit)
		return false;
	left = regs->sp - limit;
	if (limit == (unsigned long)c->stack)
		return left <= KLET_VCPU_STACK_SIZE &&
		       left >= KLET_BOOT_UPCALL_HEADROOM;
	return left <= KLET_TASK_STACK_SIZE && left >= KLET_UPCALL_HEADROOM;
}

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
	WRITE_ONCE(c->vrec.dispatch, 1);
	WRITE_ONCE(c->vrec.virq_ip, regs->ip);
	/* Order: mask first, then divert, so the stub always sees it masked. */
	WRITE_ONCE(c->vrec.irq_off, KLET_IRQ_EXPLICIT);
	regs->ip = (unsigned long)c->inst->entry->virq_entry;
	atomic_inc(&c->inst->n.virqs);
}
