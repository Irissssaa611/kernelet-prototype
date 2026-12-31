// SPDX-License-Identifier: GPL-2.0
// The endovisor owns each guest grant from publication to retirement.

#include <linux/ktime.h>
#include <linux/moduleparam.h>
#include <linux/sched.h>

#include "kernelet.h"

// The extra time is optional. The return scheduling point is unconditional.
static bool slice_extension;
module_param(slice_extension, bool, 0444);
MODULE_PARM_DESC(slice_extension,
		 "Allow rseq time slice extensions on guest return");

// The pinned timer and all grant transitions run on the carrier's CPU
// with interrupts disabled. Switch-out cancels before another task runs.
void klet_slice_end(struct klet_carrier *c, enum klet_slice_end_reason reason)
{
	struct klet_counters *n = &c->inst->n;
	bool elapsed, fired, resched;

	lockdep_assert_irqs_disabled();
	if (!c->slice_deadline_ns)
		return;

	elapsed = ktime_get_mono_fast_ns() >= c->slice_deadline_ns;
	WRITE_ONCE(c->vrec.grant, 0);
	WRITE_ONCE(c->slice_deadline_ns, 0);
	// A switch, exit or imminent scheduling pass already handles the request.
	resched = reason == KLET_SLICE_HANDBACK ||
		  reason == KLET_SLICE_SERVICE || reason == KLET_SLICE_CONFLICT;
	fired = kernelet_end_slice(resched);
	// A late handback can miss its deadline before the timer fires.
	if (fired)
		atomic_inc(&n->timer_fires);
	if (elapsed || fired)
		atomic_inc(&n->expiries);
	else if (reason == KLET_SLICE_HANDBACK) {
		if ((c->slice_id & KLET_GRANT_KIND_MASK) == KLET_GRANT_DISPATCH)
			atomic_inc(&n->irq_returns);
		else
			atomic_inc(&n->guard_returns);
	} else if (reason == KLET_SLICE_SERVICE)
		atomic_inc(&n->service_ends);
	else
		atomic_inc(&n->revocations);
}

// Only the service path runs on the Linux stack with interrupts enabled.
// Recheck after disabling IRQs in case a switch already retired this grant.
static void klet_end_on_service(struct klet_carrier *c,
				enum klet_slice_end_reason reason, u64 id)
{
	unsigned long flags;

	preempt_disable();
	local_irq_save(flags);
	if (!c->slice_deadline_ns ||
	    (reason == KLET_SLICE_HANDBACK && id != c->slice_id)) {
		local_irq_restore(flags);
		preempt_enable();
		return;
	}
	klet_slice_end(c, reason);
	local_irq_restore(flags);
	preempt_enable();
	// Also honor the restored request under none and voluntary.
	cond_resched();
}

void klet_slice_service(struct klet_carrier *c)
{
	klet_end_on_service(c, KLET_SLICE_SERVICE, 0);
}

void klet_slice_handback(struct klet_carrier *c, u64 id)
{
	klet_end_on_service(c, KLET_SLICE_HANDBACK, id);
}

static void klet_try_grant(struct klet_carrier *c, bool redirect);

// Update the grant and return true if Linux must schedule on this IRQ return.
// The return hook calls this with IRQs off. Sample requests and vetoes
// together, since a remote CPU can still change the thread flags.
bool klet_update_slice_and_check_resched(struct klet_carrier *c,
					 unsigned long deny_mask, bool redirect)
{
	unsigned long flags = read_thread_flags();

	if (!slice_extension)
		return flags & KERNELET_RESCHED_MASK;

	if (!c->slice_used && (flags & KERNELET_RESCHED_MASK) &&
	    !(flags & deny_mask)) {
		klet_try_grant(c, redirect);
		// Check both kinds of work again before resuming vOSTD.
		flags = read_thread_flags();
	}

	// Linux can reselect `current` without a switch-out notification.
	// Retire the token before asking Linux to schedule in either case.
	if (flags & KERNELET_RESCHED_MASK) {
		klet_slice_end(c, KLET_SLICE_SCHEDULE);
		return true;
	}
	if (c->slice_deadline_ns &&
	    ((flags & deny_mask) ||
	     ktime_get_mono_fast_ns() >= c->slice_deadline_ns)) {
		klet_slice_end(c, KLET_SLICE_CONFLICT);
		return true;
	}
	return false;
}

// A mask alone does not mean a handler is running. Prefer a dispatch
// over a guard, but never transfer a live grant to a nested region.
static void klet_try_grant(struct klet_carrier *c, bool redirect)
{
	enum klet_grant_kind kind;
	u64 deadline_ns;

	if (redirect || READ_ONCE(c->vrec.dispatch))
		kind = KLET_GRANT_DISPATCH;
	else if (READ_ONCE(c->vrec.preempt_info) & KLET_GUARD_COUNT_MASK)
		kind = KLET_GRANT_GUARD;
	else
		return;

	deadline_ns = kernelet_grant_slice();
	if (!deadline_ns)
		return;
	c->slice_used = true;
	c->slice_id =
		((c->slice_id & ~KLET_GRANT_KIND_MASK) + KLET_GRANT_STEP) |
		kind;
	WRITE_ONCE(c->slice_deadline_ns, deadline_ns);
	WRITE_ONCE(c->vrec.grant, c->slice_id);
	atomic_inc(kind == KLET_GRANT_DISPATCH ? &c->inst->n.irq_grants :
						 &c->inst->n.guard_grants);
}
