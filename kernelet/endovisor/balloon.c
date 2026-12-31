// SPDX-License-Identifier: GPL-2.0
// The shrinker requests free frames. Only vOSTD can remove them from the
// allocator and transfer exclusive ownership to the reclaim worker.

#include <linux/memcontrol.h>
#include <linux/mm.h>
#include <linux/sched/mm.h>
#include <linux/shrinker.h>
#include <linux/uaccess.h>
#include <linux/vmalloc.h>

#include "kernelet.h"

#define KLET_FREE_BATCH_PAGES 128
#define KLET_RECLAIM_WAIT_MS 500
#define KLET_SHRINKER_BATCH KLET_RECLAIM_PAGES

static struct shrinker *balloon_shrinker;
static struct workqueue_struct *reclaim_wq;
// Only reclaim_pages() accesses this buffer; reclaim_wq has max_active = 1.
static struct kernelet_range *reclaim_unmap_batch;
static DEFINE_SPINLOCK(pending_lock);
static LIST_HEAD(pending);
static unsigned int next_sandbox;

static unsigned long page_index(struct klet_inst *inst, unsigned long addr)
{
	return (addr - (unsigned long)inst->grant_meta) >> PAGE_SHIFT;
}

// Validate arbitrary (possibly unsorted) assign ranges.
static bool valid_assign_ranges(struct klet_inst *inst,
				struct kernelet_range *ranges, unsigned int nr,
				unsigned long limit)
{
	unsigned long total = inst->memory_max >> PAGE_SHIFT;
	unsigned long first = klet_grant_meta_pages(inst->memory_max);
	unsigned int i, j;

	for (i = 0; i < nr; i++) {
		unsigned long start = page_index(inst, ranges[i].start);
		unsigned long n = ranges[i].nr_pages;

		if (!PAGE_ALIGNED(ranges[i].start) || start < first ||
		    start >= total || !n || n > total - start || n > limit)
			return false;
		limit -= n;
		for (j = 0; j < i; j++) {
			unsigned long other = page_index(inst, ranges[j].start);

			if (start < other + ranges[j].nr_pages &&
			    other < start + n)
				return false;
		}
	}
	return true;
}

// Reclaim ranges are submitted in strictly ascending non-overlapping order.
static bool valid_reclaim_ranges(struct klet_inst *inst,
				 struct kernelet_range *ranges, unsigned int nr,
				 unsigned long limit)
{
	unsigned long total = inst->memory_max >> PAGE_SHIFT;
	unsigned long first = klet_grant_meta_pages(inst->memory_max);
	unsigned long prev_end = first;
	unsigned int i;

	for (i = 0; i < nr; i++) {
		unsigned long start = page_index(inst, ranges[i].start);
		unsigned long n = ranges[i].nr_pages;

		if (!PAGE_ALIGNED(ranges[i].start) || start < prev_end ||
		    start >= total || !n || n > total - start || n > limit)
			return false;
		limit -= n;
		prev_end = start + n;
	}
	return true;
}

// Reserve and map up to KLET_ASSIGN_CHUNK_PAGES pages from the high end of a range.
// Sets *partial if fewer than chunk_len pages were mapped due to conflict, OOM, or mapping failure.
static noinline int assign_chunk(struct klet_inst *inst, unsigned long start,
				 unsigned long chunk_len, unsigned long *mapped,
				 bool *partial)
{
	struct page *chunk[KLET_ASSIGN_CHUNK_PAGES];
	unsigned long base_idx = page_index(inst, start);
	unsigned long reserved = 0, got = 0, k;
	unsigned int max_order = ilog2(chunk_len);
	bool conflict = false;
	int err = -ENOMEM;

	// Reserve from the high end so any conflict leaves a contiguous suffix.
	for (k = chunk_len; k > 0; k--) {
		struct page **entry = &inst->grant_pages[base_idx + k - 1];

		if (cmpxchg(entry, NULL, ERR_PTR(-EBUSY))) {
			conflict = true;
			break;
		}
		reserved++;
	}
	if (!reserved) {
		*mapped = 0;
		*partial = true;
		return -EBUSY;
	}
	base_idx += chunk_len - reserved;

	while (got < reserved) {
		unsigned int order =
			min_t(unsigned int, max_order, ilog2(reserved - got));
		unsigned long run = 1UL << order;
		struct page *page = alloc_pages(
			GFP_NOWAIT | __GFP_ZERO | __GFP_ACCOUNT | __GFP_NOWARN,
			order);

		if (!page) {
			if (!order)
				break;
			max_order = order - 1;
			continue;
		}
		if (order)
			split_page(page, order);
		for (k = 0; k < run; k++)
			chunk[reserved - got - run + k] = page + k;
		got += run;
	}

	// Release the unallocated low prefix before mapping the upper suffix.
	for (k = 0; k < reserved - got; k++)
		smp_store_release(&inst->grant_pages[base_idx + k], NULL);

	if (!got) {
		*mapped = 0;
		*partial = true;
		return err;
	}

	base_idx += reserved - got;
	err = kernelet_map_grant_range((unsigned long)inst->grant_meta +
					       base_idx * PAGE_SIZE,
				       &chunk[reserved - got], got);
	if (err) {
		for (k = 0; k < got; k++) {
			__free_page(chunk[reserved - got + k]);
			smp_store_release(&inst->grant_pages[base_idx + k],
					  NULL);
		}
		*mapped = 0;
		*partial = true;
		return err;
	}

	for (k = 0; k < got; k++) {
		unsigned long idx = base_idx + k;
		struct klet_meta_slot *slot = &inst->grant_meta[idx];
		struct page *page = chunk[reserved - got + k];

		page->__folio_index = (unsigned long)slot;
		smp_store_release(&slot->page, page);
		smp_store_release(&inst->grant_pages[idx], page);
	}
	*mapped = got;
	*partial = conflict || got < chunk_len;
	return 0;
}

s64 klet_mem_assign(struct klet_inst *inst, const struct kernelet_range *input,
		    u64 nr)
{
	struct kernelet_range ranges[KLET_ASSIGN_RANGES];
	struct mem_cgroup *previous;
	unsigned int i;
	long done = 0;
	int err = 0;

	if (!nr || nr > ARRAY_SIZE(ranges) ||
	    copy_from_kernel_nofault(ranges, input, nr * sizeof(*input)) ||
	    !valid_assign_ranges(inst, ranges, nr, KLET_ASSIGN_PAGES))
		return -EINVAL;

	previous = set_active_memcg(mem_cgroup_from_css(inst->grant_css));
	for (i = 0; i < nr; i++) {
		unsigned long remaining = ranges[i].nr_pages;

		while (remaining > 0) {
			unsigned long len = min_t(unsigned long, remaining,
						  KLET_ASSIGN_CHUNK_PAGES);
			unsigned long start =
				ranges[i].start + (remaining - len) * PAGE_SIZE;
			unsigned long mapped = 0;
			bool partial = false;

			err = assign_chunk(inst, start, len, &mapped, &partial);
			done += mapped;
			if (err || partial)
				goto out;
			remaining -= mapped;
		}
	}
out:
	set_active_memcg(previous);
	if (done) {
		atomic_long_add(done, &inst->granted_pages);
		atomic64_add(done, &klet_totals.grant_allocated);
	}
	return done ? done : err;
}

static bool complete_wave_locked(struct klet_inst *inst)
{
	lockdep_assert_held(&inst->lock);
	if (inst->reclaim_wave_open || inst->reclaim_inflight)
		return false;
	if (inst->reclaim_waiter) {
		inst->reclaim_waiter->freed = inst->wave_reclaimed;
		smp_store_release(&inst->reclaim_waiter->done, true);
		inst->reclaim_waiter = NULL;
	}
	inst->wave_reclaimed = 0;
	return true;
}

// Publish Done only after the shared TLB flush, pointer clear, and bulk page release.
static void finish_slot_reclaim(struct klet_reclaim_job *job)
{
	struct klet_inst *inst = job->inst;
	struct klet_balloon_slot *shared_slot =
		&inst->balloon.slots[job->slot_idx];
	struct page *free_batch[KLET_FREE_BATCH_PAGES];
	unsigned int r, batch_nr = 0;
	unsigned long released = 0;
	unsigned long flags;
	bool wake;

	for (r = 0; r < job->nr_ranges; r++) {
		struct kernelet_range range = job->ranges[r];
		unsigned long first = page_index(inst, range.start);
		unsigned long i;

		for (i = first; i < first + range.nr_pages; i++) {
			struct page *page;

			spin_lock_irqsave(&inst->grant_lock, flags);
			page = klet_page_unmark(inst->grant_pages[i]);

			page->__folio_index = 0;
			WRITE_ONCE(inst->grant_meta[i].page, NULL);
			smp_store_release(&inst->grant_pages[i], NULL);
			spin_unlock_irqrestore(&inst->grant_lock, flags);

			// TypedIO can no longer pin this page through the grant.
			free_batch[batch_nr++] = page;
			if (batch_nr == KLET_FREE_BATCH_PAGES) {
				release_pages(free_batch, batch_nr);
				batch_nr = 0;
			}
			released++;
		}
	}
	if (batch_nr)
		release_pages(free_batch, batch_nr);

	atomic_long_sub(released, &inst->granted_pages);
	atomic64_add(released, &klet_totals.grant_released);

	spin_lock_irqsave(&inst->lock, flags);
	job->in_flight = false;
	atomic_long_set_release(&shared_slot->state, KLET_SLOT_DONE);
	inst->wave_reclaimed += released;
	if (inst->reclaim_inflight > 0)
		inst->reclaim_inflight--;
	wake = complete_wave_locked(inst);
	spin_unlock_irqrestore(&inst->lock, flags);
	if (wake)
		wake_up_all(&inst->reclaim_wait);
}

// Combine disjoint ranges from all pending slot jobs in one TLB flush.
static void reclaim_pages(struct work_struct *work)
{
	const unsigned int max_batch =
		KLET_MAX_SANDBOXES * KLET_RECLAIM_SLOTS * KLET_RECLAIM_RANGES;
	struct klet_reclaim_job *job, *next;
	unsigned int nr = 0;
	LIST_HEAD(local);

	spin_lock(&pending_lock);
	list_splice_init(&pending, &local);
	list_for_each_entry(job, &local, link)
	{
		job->queued = false;
	}
	spin_unlock(&pending_lock);

	list_for_each_entry(job, &local, link)
	{
		if (WARN_ON_ONCE(job->nr_ranges > max_batch - nr)) {
			if (nr) {
				kernelet_unmap_grant_ranges(reclaim_unmap_batch,
							    nr);
				nr = 0;
			}
			if (WARN_ON_ONCE(job->nr_ranges > max_batch))
				continue;
		}
		memcpy(&reclaim_unmap_batch[nr], job->ranges,
		       job->nr_ranges * sizeof(*reclaim_unmap_batch));
		nr += job->nr_ranges;
	}
	if (nr)
		kernelet_unmap_grant_ranges(reclaim_unmap_batch, nr);

	list_for_each_entry_safe(job, next, &local, link)
	{
		list_del(&job->link);
		finish_slot_reclaim(job);
	}
}
static DECLARE_WORK(reclaim_work, reclaim_pages);

static void unseal_reclaim_prefix(struct klet_inst *inst,
				  struct klet_reclaim_job *job,
				  unsigned int ranges, unsigned long last_first,
				  unsigned long last_end)
{
	unsigned int r;

	for (r = 0; r < ranges; r++) {
		unsigned long first = page_index(inst, job->ranges[r].start);
		unsigned long end = first + job->ranges[r].nr_pages;
		unsigned long i;

		for (i = first; i < end; i++)
			smp_store_release(
				&inst->grant_pages[i],
				klet_page_unmark(inst->grant_pages[i]));
	}
	for (; last_first < last_end; last_first++)
		smp_store_release(
			&inst->grant_pages[last_first],
			klet_page_unmark(inst->grant_pages[last_first]));
}

static void close_reclaim_wave(struct klet_inst *inst)
{
	unsigned long flags;
	bool wake;

	spin_lock_irqsave(&inst->lock, flags);
	inst->reclaim_wave_open = false;
	wake = complete_wave_locked(inst);
	spin_unlock_irqrestore(&inst->lock, flags);
	if (wake)
		wake_up_all(&inst->reclaim_wait);
}

// Each tenant mapping owns a reference. vOSTD claims the slot exclusively
// (count zero) before submitting it for reclaim. Seal grant_pages[i] so
// lookups and assignments reject it until freed.
static int seal_reclaim_ranges(struct klet_inst *inst,
			       struct klet_reclaim_job *job)
{
	unsigned long first = 0, i = 0;
	unsigned int r;

	for (r = 0; r < job->nr_ranges; r++) {
		struct kernelet_range range = job->ranges[r];

		first = page_index(inst, range.start);
		for (i = first; i < first + range.nr_pages; i++) {
			struct page *page = klet_grant_data_page(inst, i);
			struct klet_meta_slot *slot = &inst->grant_meta[i];
			struct page *sealed;

			if (!page || READ_ONCE(slot->ref_count) ||
			    READ_ONCE(slot->page) != page ||
			    page->__folio_index != (unsigned long)slot)
				goto fail;
			sealed = (struct page *)((unsigned long)page |
						 KLET_PAGE_RECLAIMING);
			if (cmpxchg(&inst->grant_pages[i], page, sealed) !=
			    page)
				goto fail;
		}
	}
	return 0;

fail:
	unseal_reclaim_prefix(inst, job, r, first, i);
	return -EINVAL;
}

s64 klet_mem_reclaim(struct klet_inst *inst)
{
	struct klet_balloon *shared = &inst->balloon;
	struct klet_balloon_slot *shared_slot = NULL;
	struct klet_reclaim_job *job = NULL;
	unsigned int s, slot_idx = 0;
	unsigned long state = 0, nr;
	unsigned long flags;
	bool last;

	spin_lock(&inst->reclaim_lock);
	spin_lock_irqsave(&inst->lock, flags);
	for (s = 0; s < KLET_RECLAIM_SLOTS; s++) {
		unsigned long st =
			atomic_long_read_acquire(&shared->slots[s].state);

		if ((st & ~KLET_SLOT_LAST) == KLET_SLOT_BUSY &&
		    !inst->reclaim_jobs[s].in_flight) {
			shared_slot = &shared->slots[s];
			slot_idx = s;
			state = st;
			job = &inst->reclaim_jobs[s];
			job->in_flight = true;
			break;
		}
	}
	spin_unlock_irqrestore(&inst->lock, flags);
	if (!shared_slot) {
		spin_unlock(&inst->reclaim_lock);
		return -EINVAL;
	}

	last = (state & KLET_SLOT_LAST) != 0;
	nr = smp_load_acquire(&shared_slot->nr_ranges);
	if (nr > KLET_RECLAIM_RANGES)
		goto fail;
	if (!nr) {
		spin_lock_irqsave(&inst->lock, flags);
		job->in_flight = false;
		atomic_long_set_release(&shared_slot->state, KLET_SLOT_EMPTY);
		spin_unlock_irqrestore(&inst->lock, flags);
		if (last)
			close_reclaim_wave(inst);
		spin_unlock(&inst->reclaim_lock);
		return 0;
	}

	job->inst = inst;
	job->slot_idx = slot_idx;
	job->nr_ranges = nr;
	memcpy(job->ranges, shared_slot->ranges, nr * sizeof(*job->ranges));
	if (!valid_reclaim_ranges(inst, job->ranges, nr, KLET_SLOT_PAGES) ||
	    seal_reclaim_ranges(inst, job))
		goto fail;

	atomic_long_set_release(&shared_slot->state, KLET_SLOT_SUBMITTED);
	spin_lock_irqsave(&inst->lock, flags);
	inst->reclaim_inflight++;
	if (last)
		inst->reclaim_wave_open = false;
	spin_unlock_irqrestore(&inst->lock, flags);

	spin_lock(&pending_lock);
	job->queued = true;
	list_add_tail(&job->link, &pending);
	spin_unlock(&pending_lock);
	spin_unlock(&inst->reclaim_lock);
	queue_work(reclaim_wq, &reclaim_work);
	return 0;

fail:
	spin_lock_irqsave(&inst->lock, flags);
	job->in_flight = false;
	atomic_long_set_release(&shared_slot->state, KLET_SLOT_FAILED);
	spin_unlock_irqrestore(&inst->lock, flags);
	close_reclaim_wave(inst);
	spin_unlock(&inst->reclaim_lock);
	return -EINVAL;
}

void klet_balloon_drain(struct klet_inst *inst)
{
	bool dropped_slots[KLET_RECLAIM_SLOTS] = {};
	unsigned int s, dropped = 0;
	unsigned long flags;
	bool wake;

	// No carrier can submit more work. Drop any queued slot jobs,
	// leaving those pages for free_grant(). Wait for any active flush.
	spin_lock(&pending_lock);
	for (s = 0; s < KLET_RECLAIM_SLOTS; s++) {
		struct klet_reclaim_job *job = &inst->reclaim_jobs[s];

		if (job->queued) {
			list_del(&job->link);
			job->queued = false;
			dropped_slots[s] = true;
			dropped++;
		}
	}
	spin_unlock(&pending_lock);

	if (dropped) {
		spin_lock_irqsave(&inst->lock, flags);
		for (s = 0; s < KLET_RECLAIM_SLOTS; s++)
			if (dropped_slots[s])
				inst->reclaim_jobs[s].in_flight = false;
		if (inst->reclaim_inflight >= dropped)
			inst->reclaim_inflight -= dropped;
		else
			inst->reclaim_inflight = 0;
		inst->reclaim_wave_open = false;
		wake = complete_wave_locked(inst);
		spin_unlock_irqrestore(&inst->lock, flags);
		if (wake)
			wake_up_all(&inst->reclaim_wait);
	}
	flush_work(&reclaim_work);
}

void klet_balloon_register_sandbox(struct klet_inst *inst)
{
	if (balloon_shrinker && inst->grant_css)
		kernelet_set_shrinker_bit(mem_cgroup_from_css(inst->grant_css),
					  balloon_shrinker->id);
}

static bool matches_memcg(const struct klet_inst *inst,
			  struct mem_cgroup *memcg)
{
	// Only the root memcg has a NULL parent css; avoids importing root_mem_cgroup.
	if (!memcg || !memcg->css.parent)
		return true;
	return inst->grant_css && mem_cgroup_from_css(inst->grant_css) == memcg;
}

static bool has_live_carrier(const struct klet_inst *inst)
{
	unsigned int i;

	for (i = 0; i < inst->nr_vcpus; i++)
		if (inst->vcpus[i])
			return true;
	return false;
}

// Both shrinker callbacks check eligibility under inst->lock.
static unsigned long reclaimable_pages(struct klet_inst *inst)
{
	struct klet_balloon *shared = &inst->balloon;
	unsigned long low, granted;
	long free;

	lockdep_assert_held(&inst->lock);
	if (inst->dying || !has_live_carrier(inst))
		return 0;
	if (inst->reclaim_wave_open || inst->reclaim_inflight ||
	    atomic_long_read(&shared->req))
		return 0;
	low = atomic_long_read_acquire(&shared->low);
	free = atomic_long_read(&shared->free_pages);
	if (!low || low > (unsigned long)LONG_MAX || free <= (long)low)
		return 0;
	granted =
		(unsigned long)max(0L, atomic_long_read(&inst->granted_pages));
	return min((unsigned long)(free - (long)low), granted);
}

static struct klet_carrier *pick_target_carrier(struct klet_inst *inst)
{
	struct klet_carrier *self =
		current->carrier_hooks ? klet_current_carrier() : NULL;
	struct klet_carrier *fallback = NULL;
	unsigned int k;

	lockdep_assert_held(&inst->lock);
	for (k = 0; k < inst->nr_vcpus; k++) {
		unsigned int idx = (inst->reclaim_vcpu + k) % inst->nr_vcpus;
		struct klet_carrier *cand = inst->vcpus[idx];

		if (!cand)
			continue;
		if (cand == self) {
			if (!fallback)
				fallback = cand;
			continue;
		}
		inst->reclaim_vcpu = (idx + 1) % inst->nr_vcpus;
		return klet_carrier_get(cand);
	}
	return fallback ? klet_carrier_get(fallback) : NULL;
}

static unsigned long request_reclaim(struct klet_inst *inst,
				     unsigned long budget,
				     struct klet_reclaim_waiter *waiter)
{
	struct klet_balloon *shared = &inst->balloon;
	struct klet_carrier *target = NULL;
	unsigned long n;

	spin_lock_irq(&inst->lock);
	n = min(reclaimable_pages(inst), budget);
	if (n) {
		inst->reclaim_wave_open = true;
		inst->wave_reclaimed = 0;
		inst->reclaim_waiter = waiter;
		atomic_long_set_release(&shared->req,
					(n << KLET_REQ_COUNT_SHIFT) |
						KLET_REQ_ACTIVE);
		// Keep the interrupt target alive past inst->lock.
		target = pick_target_carrier(inst);
	}
	spin_unlock_irq(&inst->lock);
	if (target) {
		klet_virq_raise(target, KLET_VIRQ_BALLOON);
		klet_carrier_put(target);
	}
	return n;
}

static unsigned long count_objects(struct shrinker *s,
				   struct shrink_control *sc)
{
	bool any_live = false;
	unsigned long n = 0;
	unsigned int i;

	if (!mutex_trylock(&klet_table_lock))
		return 0;
	for (i = 0; i < KLET_MAX_SANDBOXES; i++) {
		struct klet_inst *inst = klet_sandboxes[i];

		if (!inst || !matches_memcg(inst, sc->memcg))
			continue;
		spin_lock_irq(&inst->lock);
		if (!inst->dying)
			any_live = true;
		n += reclaimable_pages(inst);
		spin_unlock_irq(&inst->lock);
	}
	mutex_unlock(&klet_table_lock);
	// Returning 0 keeps the memcg shrinker bit armed while sandboxes live.
	if (n)
		return n;
	return any_live ? 0 : SHRINK_EMPTY;
}

struct waited_sandbox {
	struct klet_inst *inst;
	struct klet_reclaim_waiter waiter;
};

static unsigned long scan_objects(struct shrinker *s, struct shrink_control *sc)
{
	struct waited_sandbox waited[KLET_MAX_SANDBOXES];
	struct klet_inst *self_inst =
		current->carrier_hooks ? klet_current_carrier()->inst : NULL;
	bool may_wait = gfpflags_allow_blocking(sc->gfp_mask);
	unsigned long budget = sc->nr_to_scan;
	unsigned long deadline;
	unsigned long freed = 0;
	unsigned int nr_waited = 0, i;

	if (!mutex_trylock(&klet_table_lock))
		return SHRINK_STOP;
	for (i = 0; budget && i < KLET_MAX_SANDBOXES; i++) {
		struct klet_inst *inst = klet_sandboxes[next_sandbox];
		struct klet_reclaim_waiter *waiter = NULL;
		unsigned long requested;

		next_sandbox = (next_sandbox + 1) % KLET_MAX_SANDBOXES;
		if (!inst || !matches_memcg(inst, sc->memcg))
			continue;
		if (may_wait && inst != self_inst) {
			waiter = &waited[nr_waited].waiter;
			*waiter = (struct klet_reclaim_waiter){};
		}
		requested = request_reclaim(
			inst, min(budget, KLET_RECLAIM_PAGES), waiter);
		if (!requested)
			continue;
		budget -= requested;
		if (waiter) {
			klet_inst_get(inst);
			waited[nr_waited].inst = inst;
			nr_waited++;
		}
	}
	mutex_unlock(&klet_table_lock);

	// Stop this scan if no sandbox could accept a request.
	if (budget == sc->nr_to_scan)
		return SHRINK_STOP;

	deadline = jiffies + msecs_to_jiffies(KLET_RECLAIM_WAIT_MS);
	for (i = 0; i < nr_waited; i++) {
		struct klet_inst *inst = waited[i].inst;

		if (time_before(jiffies, deadline)) {
			wait_event_killable_timeout(
				inst->reclaim_wait,
				smp_load_acquire(&waited[i].waiter.done) ||
					READ_ONCE(inst->dying),
				deadline - jiffies);
		}
		spin_lock_irq(&inst->lock);
		if (inst->reclaim_waiter == &waited[i].waiter)
			inst->reclaim_waiter = NULL;
		if (waited[i].waiter.done)
			freed += waited[i].waiter.freed;
		spin_unlock_irq(&inst->lock);
		klet_inst_put(inst);
	}

	if (freed)
		kernelet_account_reclaimed_pages(freed);
	sc->nr_scanned = sc->nr_to_scan - budget;
	return freed;
}

int klet_balloon_init(void)
{
	reclaim_unmap_batch = kvmalloc_array(
		KLET_MAX_SANDBOXES * KLET_RECLAIM_SLOTS * KLET_RECLAIM_RANGES,
		sizeof(*reclaim_unmap_batch), GFP_KERNEL);
	if (!reclaim_unmap_batch)
		return -ENOMEM;
	reclaim_wq = alloc_workqueue("klet_reclaim", WQ_MEM_RECLAIM, 1);
	if (!reclaim_wq)
		goto err_free_batch;
	balloon_shrinker = shrinker_alloc(
		SHRINKER_MEMCG_AWARE | SHRINKER_NONSLAB, "kernelet");
	if (!balloon_shrinker)
		goto err_destroy_wq;
	balloon_shrinker->count_objects = count_objects;
	balloon_shrinker->scan_objects = scan_objects;
	balloon_shrinker->batch = KLET_SHRINKER_BATCH;
	balloon_shrinker->seeks = 1;
	shrinker_register(balloon_shrinker);
	return 0;

err_destroy_wq:
	destroy_workqueue(reclaim_wq);
	reclaim_wq = NULL;
err_free_batch:
	kvfree(reclaim_unmap_batch);
	reclaim_unmap_batch = NULL;
	return -ENOMEM;
}

void klet_balloon_exit(void)
{
	shrinker_free(balloon_shrinker);
	destroy_workqueue(reclaim_wq);
	kvfree(reclaim_unmap_batch);
	reclaim_unmap_batch = NULL;
}
