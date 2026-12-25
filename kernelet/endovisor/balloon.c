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

static int assign_page(struct klet_inst *inst, unsigned long addr)
{
	unsigned long i = page_index(inst, addr);
	struct klet_meta_slot *slot = &inst->grant_meta[i];
	struct page **entry = &inst->grant_pages[i];
	struct page *page;
	int err = -ENOMEM;

	if (cmpxchg(entry, NULL, ERR_PTR(-EBUSY)))
		return -EBUSY;
	page = alloc_page(GFP_NOWAIT | __GFP_ZERO | __GFP_ACCOUNT |
			  __GFP_NOWARN);
	if (!page)
		goto fail;
	err = kernelet_map_grant_page(addr, page);
	if (err) {
		__free_page(page);
		goto fail;
	}
	page->__folio_index = (unsigned long)slot;
	smp_store_release(&slot->page, page);
	smp_store_release(entry, page);
	atomic_long_inc(&inst->granted_pages);
	atomic64_inc(&klet_totals.grant_allocated);
	return 0;
fail:
	smp_store_release(entry, NULL);
	return err;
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
		unsigned long n = ranges[i].nr_pages;

		while (n--) {
			err = assign_page(inst,
					  ranges[i].start + n * PAGE_SIZE);
			if (err)
				goto out;
			done++;
		}
	}
out:
	set_active_memcg(previous);
	return done ? done : err;
}

// Publish Done only after the shared TLB flush and the last page release.
static void finish_sandbox_reclaim(struct klet_inst *inst)
{
	unsigned int r, released = 0;

	for (r = 0; r < inst->nr_reclaim; r++) {
		struct kernelet_range range = inst->reclaim[r];
		unsigned long first = page_index(inst, range.start);
		unsigned long i;

		for (i = first; i < first + range.nr_pages; i++) {
			struct page *page = inst->grant_pages[i];

			page->__folio_index = 0;
			WRITE_ONCE(inst->grant_meta[i].page, NULL);
			__free_page(page);
			smp_store_release(&inst->grant_pages[i], NULL);
			released++;
		}
	}
	atomic_long_sub(released, &inst->granted_pages);
	atomic64_add(released, &klet_totals.grant_released);
	atomic_set(&inst->reclaim_active, 0);
	atomic_long_set_release(&inst->balloon.state, DONE);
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

s64 klet_mem_reclaim(struct klet_inst *inst)
{
	struct klet_balloon *shared = &inst->balloon;
	unsigned long nr, r;

	if (atomic_cmpxchg(&inst->reclaim_active, 0, 1))
		return -EBUSY;
	nr = smp_load_acquire(&shared->nr_ranges);
	if (atomic_long_read_acquire(&shared->state) != BUSY || !nr ||
	    nr > ARRAY_SIZE(inst->reclaim))
		goto fail;
	memcpy(inst->reclaim, shared->ranges, nr * sizeof(*inst->reclaim));
	if (!valid_ranges(inst, inst->reclaim, nr, KLET_RECLAIM_PAGES))
		goto fail;
	for (r = 0; r < nr; r++) {
		struct kernelet_range range = inst->reclaim[r];
		unsigned long first = page_index(inst, range.start);
		unsigned long i;

		// Each tenant mapping owns a reference. vOSTD claims the slot
		// exclusively (count zero) before submitting it for reclaim.
		for (i = first; i < first + range.nr_pages; i++) {
			struct page *page = klet_grant_data_page(inst, i);
			struct klet_meta_slot *slot = &inst->grant_meta[i];

			if (!page || READ_ONCE(slot->ref_count) ||
			    READ_ONCE(slot->page) != page ||
			    page->__folio_index != (unsigned long)slot)
				goto fail;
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

// Both shrinker callbacks check eligibility under inst->lock.
static unsigned long reclaimable_pages(struct klet_inst *inst,
				       unsigned long state)
{
	struct klet_balloon *shared = &inst->balloon;
	unsigned long free, low;

	lockdep_assert_held(&inst->lock);
	if (inst->dying || !inst->vcpus[0])
		return 0;
	if (state != EMPTY && state != DONE)
		return 0;
	low = atomic_long_read_acquire(&shared->low);
	free = atomic_long_read(&shared->free_pages);
	return low && free > low ? free - low : 0;
}

static unsigned long request_reclaim(struct klet_inst *inst,
				     unsigned long budget)
{
	struct klet_balloon *shared = &inst->balloon;
	struct klet_carrier *target = NULL;
	unsigned long state, n;

	spin_lock_irq(&inst->lock);
	state = atomic_long_read(&shared->state);
	n = min(reclaimable_pages(inst, state), budget);
	if (!n)
		goto out;
	if (atomic_long_cmpxchg(&shared->state, state,
				state | (n << COUNT_SHIFT)) != state) {
		n = 0;
		goto out;
	}
	// Keep the interrupt target alive past inst->lock.
	target = klet_carrier_get(inst->vcpus[0]);
out:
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
	unsigned long n = 0;
	unsigned int i;

	if (!mutex_trylock(&klet_table_lock))
		return 0;
	for (i = 0; i < KLET_MAX_SANDBOXES; i++) {
		struct klet_inst *inst = klet_sandboxes[i];

		if (!inst)
			continue;
		spin_lock_irq(&inst->lock);
		n += reclaimable_pages(inst,
				       atomic_long_read(&inst->balloon.state));
		spin_unlock_irq(&inst->lock);
	}
	mutex_unlock(&klet_table_lock);
	return n ?: SHRINK_EMPTY;
}

static unsigned long scan_objects(struct shrinker *s, struct shrink_control *sc)
{
	unsigned long budget = sc->nr_to_scan;
	unsigned int i;

	if (!mutex_trylock(&klet_table_lock))
		return SHRINK_STOP;
	for (i = 0; budget && i < KLET_MAX_SANDBOXES; i++) {
		struct klet_inst *inst = klet_sandboxes[next_sandbox];

		next_sandbox = (next_sandbox + 1) % KLET_MAX_SANDBOXES;
		if (inst)
			budget -= request_reclaim(
				inst, min(budget, KLET_RECLAIM_PAGES));
	}
	mutex_unlock(&klet_table_lock);

	// Stop this scan if no sandbox could accept a request.
	if (budget == sc->nr_to_scan)
		return SHRINK_STOP;

	// Count only the pages requested. The worker frees them asynchronously.
	sc->nr_scanned = sc->nr_to_scan - budget;
	return 0;
}

int klet_balloon_init(void)
{
	reclaim_wq = alloc_workqueue("klet_reclaim", WQ_MEM_RECLAIM, 1);
	if (!reclaim_wq)
		return -ENOMEM;
	balloon_shrinker = shrinker_alloc(0, "kernelet");
	if (!balloon_shrinker) {
		destroy_workqueue(reclaim_wq);
		return -ENOMEM;
	}
	balloon_shrinker->count_objects = count_objects;
	balloon_shrinker->scan_objects = scan_objects;
	// Replacing an unused page needs no I/O. With the default seek cost
	// Linux can round a small sandbox's scan budget down to zero.
	balloon_shrinker->seeks = 0;
	shrinker_register(balloon_shrinker);
	return 0;
}

void klet_balloon_exit(void)
{
	shrinker_free(balloon_shrinker);
	destroy_workqueue(reclaim_wq);
}
