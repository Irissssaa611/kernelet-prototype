// SPDX-License-Identifier: GPL-2.0
// The shrinker requests free frames. Only vOSTD can remove them from the
// allocator and transfer exclusive ownership to the reclaim worker.

#include <linux/memcontrol.h>
#include <linux/mm.h>
#include <linux/sched/mm.h>
#include <linux/shrinker.h>
#include <linux/uaccess.h>

#include "kernelet.h"

enum { EMPTY, BUSY, DONE };
#define COUNT_SHIFT 2
#define KLET_ASSIGN_CHUNK 32
#define KLET_RECLAIM_WAIT_MS 200
#define KLET_SHRINKER_BATCH KLET_RECLAIM_PAGES

static struct shrinker *balloon_shrinker;
static struct workqueue_struct *reclaim_wq;
static DEFINE_SPINLOCK(pending_lock);
static LIST_HEAD(pending);
static unsigned int next_sandbox;

static unsigned long page_index(struct klet_inst *inst, unsigned long addr)
{
	return (addr - (unsigned long)inst->grant_meta) >> PAGE_SHIFT;
}

// Check the private snapshot before changing any mapping. Both services
// operate only on page-aligned data ranges outside the permanent prefix.
static bool valid_ranges(struct klet_inst *inst, struct kernelet_range *ranges,
			 unsigned int nr, unsigned long limit)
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

// Reserve and map up to KLET_ASSIGN_CHUNK pages from the high end of a range.
// Sets *partial if fewer than chunk_len pages were mapped due to conflict or OOM.
static noinline int assign_chunk(struct klet_inst *inst, unsigned long start,
				 unsigned long chunk_len, unsigned long *mapped,
				 bool *partial)
{
	struct page *chunk[KLET_ASSIGN_CHUNK];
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
	struct kernelet_range ranges[KLET_RECLAIM_RANGES];
	struct mem_cgroup *previous;
	unsigned int i;
	long done = 0;
	int err = 0;

	if (!nr || nr > ARRAY_SIZE(ranges) ||
	    copy_from_kernel_nofault(ranges, input, nr * sizeof(*input)) ||
	    !valid_ranges(inst, ranges, nr, KLET_RECLAIM_PAGES))
		return -EINVAL;

	previous = set_active_memcg(mem_cgroup_from_css(inst->grant_css));
	for (i = 0; i < nr; i++) {
		unsigned long remaining = ranges[i].nr_pages;

		while (remaining > 0) {
			unsigned long len = min_t(unsigned long, remaining,
						  KLET_ASSIGN_CHUNK);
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

// Publish Done only after the shared TLB flush, pointer clear, and page release.
static void finish_sandbox_reclaim(struct klet_inst *inst)
{
	unsigned int r, released = 0;

	for (r = 0; r < inst->nr_reclaim; r++) {
		struct kernelet_range range = inst->reclaim[r];
		unsigned long first = page_index(inst, range.start);
		unsigned long i;

		for (i = first; i < first + range.nr_pages; i++) {
			struct page *page;
			unsigned long flags;

			spin_lock_irqsave(&inst->grant_lock, flags);
			page = klet_page_unmark(inst->grant_pages[i]);

			page->__folio_index = 0;
			WRITE_ONCE(inst->grant_meta[i].page, NULL);
			smp_store_release(&inst->grant_pages[i], NULL);
			__free_page(page);
			spin_unlock_irqrestore(&inst->grant_lock, flags);
			released++;
		}
	}
	atomic_long_sub(released, &inst->granted_pages);
	atomic64_add(released, &klet_totals.grant_released);
	atomic64_add(released, &inst->reclaimed_total);
	atomic_set(&inst->reclaim_active, 0);
	atomic_long_set_release(&inst->balloon.state, DONE);
	atomic64_inc_return(&inst->reclaim_seq);
	wake_up_all(&inst->reclaim_wait);
}

// Combine disjoint ranges from all pending sandboxes in one flush.
static void reclaim_pages(struct work_struct *work)
{
	static struct kernelet_range
		batch[KLET_MAX_SANDBOXES * KLET_RECLAIM_RANGES];
	struct klet_inst *inst, *next;
	unsigned int nr = 0;
	LIST_HEAD(local);

	spin_lock(&pending_lock);
	list_splice_init(&pending, &local);
	spin_unlock(&pending_lock);
	list_for_each_entry(inst, &local, reclaim_link)
	{
		memcpy(&batch[nr], inst->reclaim,
		       inst->nr_reclaim * sizeof(*batch));
		nr += inst->nr_reclaim;
	}
	kernelet_unmap_grant_ranges(batch, nr);

	list_for_each_entry_safe(inst, next, &local, reclaim_link)
	{
		list_del(&inst->reclaim_link);
		finish_sandbox_reclaim(inst);
	}
}
static DECLARE_WORK(reclaim_work, reclaim_pages);

static void unseal_reclaim_prefix(struct klet_inst *inst, unsigned int ranges,
				  unsigned long last_first,
				  unsigned long last_end)
{
	unsigned int r;

	for (r = 0; r < ranges; r++) {
		unsigned long first = page_index(inst, inst->reclaim[r].start);
		unsigned long end = first + inst->reclaim[r].nr_pages;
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

s64 klet_mem_reclaim(struct klet_inst *inst)
{
	struct klet_balloon *shared = &inst->balloon;
	unsigned long nr, r;

	if (atomic_cmpxchg(&inst->reclaim_active, 0, 1))
		return -EBUSY;
	nr = smp_load_acquire(&shared->nr_ranges);
	if (atomic_long_read_acquire(&shared->state) != BUSY ||
	    nr > ARRAY_SIZE(inst->reclaim))
		goto fail;
	if (!nr) {
		atomic_set(&inst->reclaim_active, 0);
		atomic_long_set_release(&shared->state, EMPTY);
		atomic64_inc_return(&inst->reclaim_seq);
		wake_up_all(&inst->reclaim_wait);
		return 0;
	}
	memcpy(inst->reclaim, shared->ranges, nr * sizeof(*inst->reclaim));
	if (!valid_ranges(inst, inst->reclaim, nr, KLET_RECLAIM_PAGES))
		goto fail;
	for (r = 0; r < nr; r++) {
		struct kernelet_range range = inst->reclaim[r];
		unsigned long first = page_index(inst, range.start);
		unsigned long i;

		// Each tenant mapping owns a reference. vOSTD claims the slot
		// exclusively (count zero) before submitting it for reclaim.
		// Seal grant_pages[i] so lookups and assignments reject it until freed.
		for (i = first; i < first + range.nr_pages; i++) {
			struct page *page = klet_grant_data_page(inst, i);
			struct klet_meta_slot *slot = &inst->grant_meta[i];
			struct page *sealed;

			if (!page || READ_ONCE(slot->ref_count) ||
			    READ_ONCE(slot->page) != page ||
			    page->__folio_index != (unsigned long)slot) {
				unseal_reclaim_prefix(inst, r, first, i);
				goto fail;
			}
			sealed = (struct page *)((unsigned long)page |
						 KLET_PAGE_RECLAIMING);
			if (cmpxchg(&inst->grant_pages[i], page, sealed) !=
			    page) {
				unseal_reclaim_prefix(inst, r, first, i);
				goto fail;
			}
		}
	}
	inst->nr_reclaim = nr;
	spin_lock(&pending_lock);
	list_add_tail(&inst->reclaim_link, &pending);
	spin_unlock(&pending_lock);
	queue_work(reclaim_wq, &reclaim_work);
	return 0;
fail:
	atomic_set(&inst->reclaim_active, 0);
	return -EINVAL;
}

void klet_balloon_drain(struct klet_inst *inst)
{
	// No carrier can submit more work. Drop a batch still on the queue,
	// leaving those pages for free_grant(). Wait for any active flush.
	spin_lock(&pending_lock);
	if (!list_empty(&pending)) {
		struct klet_inst *entry;

		list_for_each_entry(entry, &pending, reclaim_link)
		{
			if (entry == inst) {
				list_del(&inst->reclaim_link);
				break;
			}
		}
	}
	spin_unlock(&pending_lock);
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
static unsigned long reclaimable_pages(struct klet_inst *inst,
				       unsigned long state)
{
	struct klet_balloon *shared = &inst->balloon;
	long free;
	unsigned long low;

	lockdep_assert_held(&inst->lock);
	if (inst->dying || !has_live_carrier(inst))
		return 0;
	if (state != EMPTY && state != DONE)
		return 0;
	low = atomic_long_read_acquire(&shared->low);
	free = atomic_long_read(&shared->free_pages);
	return low && free > (long)low ? (unsigned long)(free - (long)low) : 0;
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
				     unsigned long budget, s64 *out_seq,
				     s64 *out_reclaimed)
{
	struct klet_balloon *shared = &inst->balloon;
	struct klet_carrier *target = NULL;
	unsigned long state, n;

	spin_lock_irq(&inst->lock);
	for (;;) {
		state = atomic_long_read(&shared->state);
		n = min(reclaimable_pages(inst, state), budget);
		if (!n)
			break;
		*out_seq = atomic64_read(&inst->reclaim_seq);
		*out_reclaimed = atomic64_read(&inst->reclaimed_total);
		if (atomic_long_cmpxchg(&shared->state, state,
					state | (n << COUNT_SHIFT)) == state) {
			// Keep the interrupt target alive past inst->lock.
			target = pick_target_carrier(inst);
			break;
		}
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
		n += reclaimable_pages(inst,
				       atomic_long_read(&inst->balloon.state));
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
	s64 seq;
	s64 reclaimed;
};

static unsigned long scan_objects(struct shrinker *s, struct shrink_control *sc)
{
	struct waited_sandbox waited[KLET_MAX_SANDBOXES];
	struct klet_inst *self_inst =
		current->carrier_hooks ? klet_current_carrier()->inst : NULL;
	bool may_wait = gfpflags_allow_blocking(sc->gfp_mask);
	unsigned long budget = sc->nr_to_scan;
	unsigned long freed = 0;
	unsigned int nr_waited = 0, i;

	if (!mutex_trylock(&klet_table_lock))
		return SHRINK_STOP;
	for (i = 0; budget && i < KLET_MAX_SANDBOXES; i++) {
		struct klet_inst *inst = klet_sandboxes[next_sandbox];
		unsigned long requested;
		s64 seq = 0, reclaimed_before = 0;

		next_sandbox = (next_sandbox + 1) % KLET_MAX_SANDBOXES;
		if (!inst || !matches_memcg(inst, sc->memcg))
			continue;
		requested = request_reclaim(inst,
					    min(budget, KLET_RECLAIM_PAGES),
					    &seq, &reclaimed_before);
		if (!requested)
			continue;
		budget -= requested;
		if (may_wait && inst != self_inst) {
			klet_inst_get(inst);
			waited[nr_waited].inst = inst;
			waited[nr_waited].seq = seq;
			waited[nr_waited].reclaimed = reclaimed_before;
			nr_waited++;
		}
	}
	mutex_unlock(&klet_table_lock);

	// Stop this scan if no sandbox could accept a request.
	if (budget == sc->nr_to_scan)
		return SHRINK_STOP;

	for (i = 0; i < nr_waited; i++) {
		struct klet_inst *inst = waited[i].inst;
		s64 seq = waited[i].seq;

		wait_event_killable_timeout(
			inst->reclaim_wait,
			atomic64_read(&inst->reclaim_seq) != seq ||
				atomic_long_read(&inst->balloon.state) ==
					EMPTY ||
				READ_ONCE(inst->dying),
			msecs_to_jiffies(KLET_RECLAIM_WAIT_MS));
		if (atomic64_read(&inst->reclaim_seq) != seq) {
			s64 after = atomic64_read(&inst->reclaimed_total);

			if (after > waited[i].reclaimed)
				freed += (unsigned long)(after -
							 waited[i].reclaimed);
		}
		klet_inst_put(inst);
	}

	if (freed)
		kernelet_account_reclaimed_pages(freed);
	sc->nr_scanned = sc->nr_to_scan - budget;
	return freed;
}

int klet_balloon_init(void)
{
	reclaim_wq = alloc_workqueue("klet_reclaim", WQ_MEM_RECLAIM, 1);
	if (!reclaim_wq)
		return -ENOMEM;
	balloon_shrinker = shrinker_alloc(
		SHRINKER_MEMCG_AWARE | SHRINKER_NONSLAB, "kernelet");
	if (!balloon_shrinker) {
		destroy_workqueue(reclaim_wq);
		return -ENOMEM;
	}
	balloon_shrinker->count_objects = count_objects;
	balloon_shrinker->scan_objects = scan_objects;
	balloon_shrinker->batch = KLET_SHRINKER_BATCH;
	// Replacing an unused page needs no I/O. With seeks = 1, priority 0
	// scans 2 * freeable so small sandboxes and drop_caches finish in one
	// pass while large reclaims use 16 MiB batches instead of 1 MiB.
	balloon_shrinker->seeks = 1;
	shrinker_register(balloon_shrinker);
	return 0;
}

void klet_balloon_exit(void)
{
	shrinker_free(balloon_shrinker);
	destroy_workqueue(reclaim_wq);
}
