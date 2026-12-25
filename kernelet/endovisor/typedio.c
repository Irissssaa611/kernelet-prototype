// SPDX-License-Identifier: GPL-2.0
// Trusted Linux adapters for the Rust TypedIO host framework.
#include <linux/cgroup.h>
#include <linux/elf.h>
#include <linux/highmem.h>
#include <linux/memcontrol.h>
#include <linux/module.h>
#include <linux/overflow.h>
#include <linux/sched/mm.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include <linux/vmalloc.h>
#include "kernelet.h"
#include "typedio.h"

// Every dynamic Rust allocation retains module text until its deferred free.
// Module-init registry storage is the sole exception and is freed at module exit.
struct tio_alloc {
	struct work_struct work;
	bool held;
};
static bool initializing;
static struct workqueue_struct *typedio_wq;
// Queues work reserved by trusted adapters before entering completion context.
void tio_c_queue_work(struct work_struct *work)
{
	queue_work(typedio_wq, work);
}

static void tio_free_work(struct work_struct *work)
{
	struct tio_alloc *allocation =
		container_of(work, struct tio_alloc, work);
	bool held = allocation->held;

	kvfree(allocation);
	if (held)
		module_put(THIS_MODULE);
}

void *tio_c_alloc(size_t size, size_t align)
{
	struct tio_alloc *allocation;
	void *ptr;
	size_t total;

	align = max(align, sizeof(void *));
	if (!is_power_of_2(align) ||
	    check_add_overflow(size, sizeof(*allocation) + sizeof(void *),
			       &total) ||
	    check_add_overflow(total, align - 1, &total))
		return NULL;
	allocation = kvmalloc(total, GFP_KERNEL_ACCOUNT | __GFP_NOWARN);
	if (!allocation)
		return NULL;
	INIT_WORK(&allocation->work, tio_free_work);
	allocation->held = !initializing;
	if (allocation->held)
		__module_get(THIS_MODULE);
	ptr = PTR_ALIGN((void *)(allocation + 1) + sizeof(void *), align);
	((struct tio_alloc **)ptr)[-1] = allocation;
	return ptr;
}

void tio_c_free(void *ptr)
{
	struct tio_alloc *allocation = ((struct tio_alloc **)ptr)[-1];

	// Even the last drop in a bio callback may own vmalloc-backed metadata.
	// The already embedded work record makes this path allocation-free.
	if (allocation->held)
		queue_work(typedio_wq, &allocation->work);
	else
		kvfree(allocation);
}

struct tio_lock {
	union {
		spinlock_t spin;
		struct mutex mutex;
	};
};
void *tio_c_lock_new(bool sleeping)
{
	struct tio_lock *lock = tio_c_alloc(sizeof(*lock), __alignof__(*lock));

	if (!lock)
		return NULL;
	if (sleeping)
		mutex_init(&lock->mutex);
	else
		spin_lock_init(&lock->spin);
	return lock;
}
void tio_c_lock_free(void *lock)
{
	tio_c_free(lock);
}
unsigned long tio_c_lock(struct tio_lock *lock, bool sleeping)
{
	unsigned long flags = 0;

	if (sleeping)
		mutex_lock(&lock->mutex);
	else
		spin_lock_irqsave(&lock->spin, flags);
	return flags;
}
void tio_c_unlock(struct tio_lock *lock, bool sleeping, unsigned long flags)
{
	if (sleeping)
		mutex_unlock(&lock->mutex);
	else
		spin_unlock_irqrestore(&lock->spin, flags);
}

// Pin under the same lock that excludes removal of the last grant reference.
// Sealed/reclaiming pages are rejected. A lease never relies on grant mappings.
int tio_c_grant_pin(struct klet_inst *inst, u64 paddr, u64 len, u32 max_pages,
		    struct page **out)
{
	u64 base = (unsigned long)inst->grant_meta, end, first, nr;
	unsigned long flags;
	unsigned int i;
	int result = -EINVAL;

	if (!base || !len || paddr < base ||
	    check_add_overflow(paddr, len, &end) ||
	    end - base > inst->memory_max)
		return -EINVAL;
	first = (paddr - base) >> PAGE_SHIFT;
	nr = DIV_ROUND_UP((paddr & ~PAGE_MASK) + len, PAGE_SIZE);
	if (!nr || nr > max_pages || max_pages > 256)
		return -EINVAL;
	spin_lock_irqsave(&inst->grant_lock, flags);
	if (!inst->grant_pages || inst->typedio_detached)
		goto unlock;
	for (i = 0; i < nr; i++) {
		struct page *page = klet_grant_data_page(inst, first + i);

		if (!page)
			goto rollback;
		get_page(page);
		out[i] = page;
	}
	result = nr;
	goto unlock;
rollback:
	while (i)
		put_page(out[--i]);
unlock:
	spin_unlock_irqrestore(&inst->grant_lock, flags);
	return result;
}
void tio_c_unpin(struct page **pages, size_t nr)
{
	while (nr)
		put_page(pages[--nr]);
}
void tio_c_page_copy(struct page *page, size_t offset, void *bytes, size_t len,
		     bool write)
{
	void *mapping = kmap_local_page(page);
	void *source = write ? bytes : mapping + offset;
	void *destination = write ? mapping + offset : bytes;

	// Opaque byte access, matching vOSTD's shared/untyped-memory copy model.
	asm volatile("rep movsb"
		     : "+D"(destination), "+S"(source), "+c"(len)
		     :
		     : "memory");
	kunmap_local(mapping);
}

static bool contains(u64 base, u64 size, u64 ptr, size_t len)
{
	return ptr >= base && ptr - base <= size && len <= size - (ptr - base);
}
static bool owned_range(struct klet_inst *inst, u64 ptr, size_t len, bool write)
{
	unsigned int i;

	if (len > 4192 || ptr + len < ptr)
		return false;
	if (contains(
		    (unsigned long)inst->grant_meta +
			    klet_grant_meta_pages(inst->memory_max) * PAGE_SIZE,
		    inst->memory_max -
			    klet_grant_meta_pages(inst->memory_max) * PAGE_SIZE,
		    ptr, len))
		return true;
	for (i = 0; i < inst->kind->nr_segments; i++) {
		struct klet_image_segment *segment = &inst->kind->segments[i];

		if ((!write || (segment->flags & PF_W)) &&
		    contains((unsigned long)inst->image_base + segment->offset,
			     segment->memsz, ptr, len))
			return true;
	}
	return klet_kstack_contains(inst, ptr, len);
}
int tio_c_copy_from(struct klet_inst *inst, void *dst, u64 src, size_t len)
{
	if (!owned_range(inst, src, len, false))
		return -EFAULT;
	return copy_from_kernel_nofault(dst, (void *)src, len);
}
int tio_c_copy_to(struct klet_inst *inst, u64 dst, const void *src, size_t len)
{
	if (!owned_range(inst, dst, len, true))
		return -EFAULT;
	return copy_to_kernel_nofault((void *)dst, src, len);
}

// The routing lock is separate from inst->lock, whose legacy callers need not
// disable IRQs. A bio completion must never take that process-context lock.
// Publication/removal runs under inst->lock, then typedio_irq_lock. The carrier
// stays alive until removal; notification holds the routing lock through raise.
void klet_typedio_carrier_online(struct klet_carrier *carrier)
{
	struct klet_inst *inst = carrier->inst;
	unsigned long flags;

	spin_lock_irqsave(&inst->typedio_irq_lock, flags);
	inst->typedio_vcpus[carrier->vcpu] = carrier;
	spin_unlock_irqrestore(&inst->typedio_irq_lock, flags);
}
void klet_typedio_carrier_offline(struct klet_carrier *carrier)
{
	struct klet_inst *inst = carrier->inst;
	unsigned long flags;

	spin_lock_irqsave(&inst->typedio_irq_lock, flags);
	if (inst->typedio_vcpus[carrier->vcpu] == carrier)
		inst->typedio_vcpus[carrier->vcpu] = NULL;
	spin_unlock_irqrestore(&inst->typedio_irq_lock, flags);
}
void tio_c_notify(struct klet_inst *inst, u32 vcpu, u32 line)
{
	struct klet_carrier *carrier = NULL;
	unsigned long flags;
	unsigned int i;

	if (line >= 256)
		return;
	spin_lock_irqsave(&inst->typedio_irq_lock, flags);
	if (!READ_ONCE(inst->dying)) {
		if (vcpu < inst->nr_vcpus)
			carrier = inst->typedio_vcpus[vcpu];
		for (i = 0; !carrier && i < inst->nr_vcpus; i++)
			carrier = inst->typedio_vcpus[i];
		if (carrier) {
			atomic64_or(BIT_ULL(line % 64),
				    &inst->typedio_lines.pending[line / 64]);
			klet_virq_raise(carrier, KLET_VIRQ_LINES);
		}
	}
	spin_unlock_irqrestore(&inst->typedio_irq_lock, flags);
}

struct tio_work {
	struct work_struct work;
	void (*run)(void *);
	void *data;
	struct mem_cgroup *memcg;
};
static void tio_run_work(struct work_struct *work)
{
	struct tio_work *item = container_of(work, struct tio_work, work);

	struct mem_cgroup *previous = set_active_memcg(item->memcg);

	item->run(item->data);
	set_active_memcg(previous);
	if (item->memcg)
		css_put(&item->memcg->css);
	kfree(item);
	module_put(THIS_MODULE);
}
int tio_c_defer(void (*run)(void *), void *data)
{
	struct tio_work *item = kmalloc(sizeof(*item), GFP_KERNEL_ACCOUNT);

	if (!item)
		return -ENOMEM;
	item->run = run;
	item->data = data;
	item->memcg = NULL;
#ifdef CONFIG_MEMCG
	// TypedIO service/attachment scopes install the sandbox's memcg.
	// Retain it across worker execution, including nested deferrals.
	item->memcg = current->active_memcg;
	if (item->memcg)
		css_get(&item->memcg->css);
#endif
	INIT_WORK(&item->work, tio_run_work);
	__module_get(THIS_MODULE);
	queue_work(typedio_wq, &item->work);
	return 0;
}
void __noreturn tio_c_panic(void)
{
	panic("TypedIO host Rust panic");
}
void tio_c_print(const char *bytes, size_t len)
{
	pr_info("typedio: %.*s\n", (int)min_t(size_t, len, 4096), bytes);
}

s64 klet_typedio_service(struct klet_inst *inst, u32 vcpu, u64 op, u64 a0,
			 u64 a1, u64 a2, u64 a3)
{
	struct mem_cgroup *previous;
	s64 result;

	// Carrier migration cannot redirect retained queue/backend allocations.
	previous = set_active_memcg(mem_cgroup_from_css(inst->grant_css));
	result = tio_service(inst->typedio, vcpu, op, a0, a1, a2, a3);
	set_active_memcg(previous);
	return result;
}

long klet_typedio_attach(struct klet_inst *inst,
			 const struct klet_device __user *arg)
{
	struct klet_device dev;
	struct cgroup_subsys_state *css;
	struct mem_cgroup *previous;
	bool same;
	long result;

	if (copy_from_user(&dev, arg, sizeof(dev)))
		return -EFAULT;
	rcu_read_lock();
	same = task_dfl_cgroup(current) == inst->cgrp;
	rcu_read_unlock();
	if (!same)
		return -EPERM;
	mutex_lock(&inst->mutex);
	if (READ_ONCE(inst->started) || READ_ONCE(inst->dying)) {
		result = -EBUSY;
		goto out;
	}
	if (dev.type == KLET_DEVICE_BLOCK) {
		result = klet_typedio_block_attach(inst, &dev);
		goto out;
	}
	if (dev.type == KLET_DEVICE_VSOCK) {
		result = klet_typedio_vsock_attach(inst, &dev);
		goto out;
	}
	if (dev.type != KLET_DEVICE_RAMDISK) {
		result = -EOPNOTSUPP;
		goto out;
	}
	if (dev.fd != -1 || !dev.value || dev.flags & ~KLET_DEVICE_READONLY) {
		result = -EINVAL;
		goto out;
	}
	css = cgroup_get_e_css(inst->cgrp, &memory_cgrp_subsys);
	previous = set_active_memcg(mem_cgroup_from_css(css));
	if (!inst->typedio)
		inst->typedio = tio_instance_new((unsigned long)inst);
	result = inst->typedio ? tio_attach(inst->typedio, dev.type, dev.flags,
					    dev.value) :
				 -ENOMEM;
	set_active_memcg(previous);
	css_put(css);
out:
	mutex_unlock(&inst->mutex);
	return result;
}
void klet_typedio_detach(struct klet_inst *inst)
{
	unsigned long flags;

	mutex_lock(&inst->mutex);
	if (inst->typedio) {
		tio_detach(inst->typedio);
		inst->typedio = 0;
	}
	// After Rust clears its route under its IRQ-safe lock, no new pin or
	// notification can enter. Teardown can release the grant without waiting.
	spin_lock_irqsave(&inst->grant_lock, flags);
	inst->typedio_detached = true;
	spin_unlock_irqrestore(&inst->grant_lock, flags);
	mutex_unlock(&inst->mutex);
}
int klet_typedio_init(void)
{
	int err;

	typedio_wq = alloc_workqueue("typedio", WQ_UNBOUND | WQ_MEM_RECLAIM, 0);
	if (!typedio_wq)
		return -ENOMEM;
	initializing = true;
	err = tio_init();
	initializing = false;
	if (!err) {
		err = klet_typedio_vsock_init();
		if (err)
			tio_exit();
	}
	if (err)
		destroy_workqueue(typedio_wq);
	return err;
}
void klet_typedio_exit(void)
{
	klet_typedio_vsock_exit();
	tio_exit();
	// A worker may have just dropped the last module reference. Wait for its
	// return to workqueue code before the module's text can be unmapped.
	destroy_workqueue(typedio_wq);
}

// Copies tenant memory with the same no-VMA fault fixup as vOSTD user_access.
// The Rust adapter bounds the user range and retains the reserved host range.
size_t tio_c_pipe_tenant_copy(u64 host, u64 user, size_t len, bool write,
			      u64 *fault)
{
	struct klet_user_access_op op = {
		.kind = KLET_ACCESS_COPY,
		.src = (const void *)(write ? user : host),
	};
	struct klet_access_result result =
		klet_user_access((void *)(write ? host : user), len, op);

	*fault = result.error_code;
	return len - result.value;
}
