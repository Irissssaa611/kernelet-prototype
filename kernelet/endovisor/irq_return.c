// SPDX-License-Identifier: GPL-2.0
// Schedule, terminate or deliver a virtual interrupt on return to guest code.

#include <linux/sched/signal.h>
#include <asm/ptrace.h>
#include <asm/trap_pf.h>
#include <asm/trapnr.h>

#include "kernelet.h"

enum klet_stack_room { KLET_STACK_INVALID, KLET_STACK_SHORT, KLET_STACK_READY };

static enum klet_stack_room klet_upcall_room(struct klet_carrier *c,
					     struct pt_regs *regs)
{
	u64 limit = READ_ONCE(c->vrec.stack_limit);
	u64 left = regs->sp - (unsigned long)c->stack;

	// A synchronous fault can also interrupt a virtual IRQ callback.
	if (left && left <= KLET_VCPU_STACK_SIZE)
		return left >= KLET_BOOT_UPCALL_HEADROOM ? KLET_STACK_READY :
							   KLET_STACK_SHORT;
	left = regs->sp - limit;
	if (!limit || !left || left > KLET_TASK_STACK_SIZE)
		return KLET_STACK_INVALID;
	return left >= KLET_UPCALL_HEADROOM ? KLET_STACK_READY :
					      KLET_STACK_SHORT;
}

// Mask further redirects until the interrupted task has taken its own copy.
// A handler must never inherit an interrupted user access's AC bit.
static void klet_redirect(struct klet_carrier *c, struct pt_regs *regs)
{
	c->upcall.ip = regs->ip;
	c->upcall.flags = regs->flags;
	c->upcall.irq_off = READ_ONCE(c->vrec.irq_off);
	WRITE_ONCE(c->vrec.irq_off, KLET_IRQ_EXPLICIT);
	regs->flags &= ~X86_EFLAGS_AC;
	regs->ip = (unsigned long)c->inst->entry->virq_entry;
}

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

	redirect = atomic_read(&c->vrec.pending) && !klet_irq_off(c) &&
		   klet_upcall_room(c, regs) == KLET_STACK_READY;
	if (klet_update_slice_and_check_resched(c, deny_mask, redirect)) {
		atomic_inc(&c->inst->n.return_rescheds);
		return KERNELET_IRQ_SCHEDULE;
	}

	// Only vOSTD consumes pending events. A masked IRQ or a short
	// stack leaves them pending for a later return or unmask.
	if (redirect) {
		WRITE_ONCE(c->vrec.dispatch, 1);
		klet_redirect(c, regs);
		atomic_inc(&c->inst->n.virqs);
	}
	return KERNELET_IRQ_RESUME;

terminate:
	klet_slice_end(c, KLET_SLICE_EXIT);
	c->evicted = true;
	klet_redirect_to_exit(regs);
	return KERNELET_IRQ_HOST;
}

// Resume at OSTD's recovery instruction with the copy progress in `RCX` intact.
static bool klet_fixup_copy(struct klet_inst *inst, struct pt_regs *regs)
{
	const struct klet_kind *kind = inst->kind;
	unsigned long base = (unsigned long)inst->image_base;
	unsigned int i;

	for (i = 0; i < kind->nr_fixups; i++) {
		const struct klet_image_reloc *pair =
			&kind->relocs[kind->first_fixup + 2 * i];

		if (pair[0].addend != regs->ip - base)
			continue;
		regs->flags &= ~X86_EFLAGS_AC;
		regs->ip = base + pair[1].addend;
		return true;
	}
	return false;
}

// Called after Linux's SMAP check and before VMA lookup, with IRQs off.
// Synchronous faults must be delivered even under a guest IRQ guard.
bool klet_on_kernel_page_fault(struct pt_regs *regs, unsigned long address,
			       unsigned long error_code)
{
	struct klet_carrier *c = klet_current_carrier();
	struct klet_upcall *fault = &c->upcall;

	if (c->task != current || !klet_in_kernelet(c) ||
	    !klet_in_image_text(c->inst, regs->ip) || !klet_space_current(c) ||
	    address >= TASK_SIZE_MAX ||
	    (error_code & ~(X86_PF_PROT | X86_PF_WRITE)) ||
	    !(regs->flags & X86_EFLAGS_IF) || READ_ONCE(fault->vector))
		return false;

	switch (klet_upcall_room(c, regs)) {
	case KLET_STACK_INVALID:
		return false;
	case KLET_STACK_SHORT:
		if (!klet_fixup_copy(c->inst, regs))
			return false;
		break;
	case KLET_STACK_READY:
		fault->addr = address;
		fault->error_code = error_code;
		fault->sp = regs->sp;
		fault->cs = regs->cs;
		fault->ss = regs->ss;
		WRITE_ONCE(fault->vector, X86_TRAP_PF);
		klet_redirect(c, regs);
		break;
	}
	atomic64_inc(&c->inst->mem_stats->kernel_faults);
	return true;
}
