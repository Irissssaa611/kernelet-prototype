# Tenant memory on Linux's page tables

Suppose the kernel proper maps two adjacent 4 KiB pages in a new `VmSpace`.
The first `cursor.map(frame, prop)` has to ask Linux for page tables.
If both addresses fall in the same 2 MiB region, the second map can finish entirely in vOSTD.
How can both mappings appear in the page table that Linux loads for the carrier?

## The problem

<div class="background">

**Linux: address spaces and virtual memory areas.** A Linux address space (`struct mm_struct`, or `mm`) holds a page-table root (`mm->pgd`).
For an ordinary process Linux also tracks virtual memory areas (VMAs).
Each VMA describes a range of addresses, the permitted accesses and how to obtain a page when an access faults.
The processor walks the page tables. Linux consults the VMAs in software.

</div>

The tenant kernel already decides which ranges are valid and how to handle a fault.
Giving Linux a second description of those ranges would leave the two kernels responsible for keeping their decisions in sync.

**Each `VmSpace` has a Linux `mm` with no VMAs.**
Linux allocates the page-table pages and installs the links between them.
vOSTD writes the final entries, called *leaves*, through [Linux's direct map](the-kernelet-abi.md#the-grant-and-the-direct-map).
The processor uses those same entries when it runs the tenant program.

```mermaid
flowchart TB
    kp["Kernel proper"] -->|"map, protect, unmap"| v["vOSTD cursor"]
    v -->|"allocate missing tables, reclaim empty tables, flush translations"| e["Endovisor and Linux"]
    e -->|"install links"| upper["Upper levels of the tenant page table"]
    upper -->|"one link per 2 MiB region"| l1["L1 table with 512 leaf slots"]
    v -->|"read and write through the direct map"| l1
    u["Tenant program"] -->|"hardware page walk"| upper
    l1 -->|"each occupied slot names one frame"| f["Sandbox grant"]
```

## Creating a space

`VmSpace::new()` calls `vm_create`. The endovisor reserves a slot in the sandbox's space array and calls `kernelet_mm_alloc(inst->owner)`.
The holder's main thread is the owner for memory accounting. The sandbox pins that task because the carrier creating the space can exit while the space is still in use.

The endovisor initializes the slot's wait queue and [range lock](what-vostd-adds-on-top.md#the-range-lock), then publishes the root's host physical address in the shared record.

*Unchanged from `endovisor/space.c`: part of `klet_do_vm_create`.*

```c
	WRITE_ONCE(sp->rec->root_paddr, (u64)__pa(mm->pgd));
	sp->rec->gen++;
	atomic_set(&sp->users, 1); /* the space's own reference */
	smp_store_release(&sp->live, true);
```

The returned ID is the slot index plus one. Zero means that no space is selected.
With the root available, vOSTD can populate the new address space while the carrier is still running in the old one.
For example, `fork` can populate a child's page tables before the child runs.

## The address-space switch

A cursor can name any space it holds, but a [copy from a user address](what-vostd-adds-on-top.md#copying-to-and-from-the-tenant) uses the carrier's current page table.
The kernel proper can make that copy immediately after `activate`, before the next trip to user mode.
For this reason `vm_activate` switches the carrier first and publishes the selected ID second.

*Unchanged from `endovisor/space.c`: part of `klet_do_vm_activate`.*

```c
	WRITE_ONCE(c->adopted_epoch, 0);
	klet_switch_space(c, sp);
	WRITE_ONCE(c->vrec.space, id);
```

For a different nonzero space, `klet_switch_space` takes a reference to the new `mm`, switches to it and calls `mmput_async` on the old one.
Deferring the last release lets the switch run with virtual interrupts masked.

<div class="background">

**Linux: changing a task's address space.** Linux switches a task's address space in two places, neither usable by a user task, and a module cannot write a third. Linux has the operation twice: for a kernel thread that borrows a user address space ([`kthread_use_mm()`](https://elixir.bootlin.com/linux/v6.12/source/kernel/kthread.c#L1439)), and for `execve` ([`exec_mmap()`](https://elixir.bootlin.com/linux/v6.12/source/fs/exec.c#L958)), which replaces a process's address space with a fresh one. Neither will do for a user task that wants to swap between address spaces it holds references to: the first warns if its caller is not a kernel thread and takes the references a kernel thread needs, which a user task must not, and the second is private to `exec` and drops the task's reference to the old space. And a module cannot write its own, because everything the switch touches is private to the core kernel.

</div>

With the task locked and interrupts disabled, `kernelet_switch_mm` updates `mm` and `active_mm` and loads the new page table with `switch_mm_irqs_off`.
It consumes the caller's reference to the new space and returns the old one.

*Simplified from `linux/patches/kernelet/0001-carrier-hooks.patch`: `kernelet_switch_mm`, `kernelet_mm_alloc`.*

```c
struct mm_struct *kernelet_switch_mm(struct mm_struct *mm)
{
	struct task_struct *tsk = current;
	struct mm_struct *old_mm;

	if (tsk->mm == mm)
		return mm;
	sched_mm_cid_before_execve(tsk);      /* release the old space's concurrency id ... */
	task_lock(tsk);
	local_irq_disable();
	old_mm = tsk->active_mm;
	tsk->active_mm = mm;
	tsk->mm = mm;
	membarrier_update_current_mm(mm);
	switch_mm_irqs_off(old_mm, mm, tsk);  /* load the page table */
	local_irq_enable();
	task_unlock(tsk);
	lru_gen_use_mm(mm);
	sched_mm_cid_after_execve(tsk);       /* ... and take one in the new */
	return old_mm;
}

struct mm_struct *kernelet_mm_alloc(struct task_struct *owner)
{
	struct mm_struct *mm = mm_alloc();
	WRITE_ONCE(mm->owner, owner);
	lru_gen_add_mm(mm);                   /* once, here; never per switch */
	return mm;
}
```

The two `lru_gen_*` calls are for Linux's multi-generational page reclaim, which keeps a list of the address spaces it may scan: a new space is put on it once, and a switch marks the space as in use.

The two `sched_mm_cid_*` brackets are not optional. Linux gives each address space a small pool of *concurrency ids*, one per processor currently running one of its tasks, which programs may use to index per-processor data; a task that changes address space must return its id to the old space and take one from the new. Without the brackets a carrier would leak one concurrency id per switch, invisibly, until the pool ran dry and the scheduler spun forever under a run-queue lock. That is the kind of bookkeeping that makes the helper belong in Linux rather than in a module.

On the way back to user mode, the carrier checks that the slot is live and still names the Linux `mm` it holds.
Its reference prevents a replacement from reusing that address.

The flat syscall path can reuse this validation across calls.
Before checking the selected space, the carrier reads the instance's address space epoch.
On success it remembers that epoch for a nonzero space ID.
A call to `vm_activate` invalidates the saved epoch. vOSTD skips the call if the requested space is already active.
Destroying any space advances the instance's epoch after marking the slot dead.
This also invalidates carriers on other virtual CPUs without requiring a lock on syscall return.
The next return with a mismatched epoch takes the full validation path, even if the destroyed space belonged to another process.
The counter stops at its maximum value, which carriers never cache.

## The four edits

**Map a frame.** The kernel proper hands an exclusive cursor a `UFrame`.
vOSTD checks that the address is page-aligned and lies between `0x10000` (inclusive) and `MAX_USERSPACE_VADDR` (exclusive).
It obtains the host physical address from the frame's [grant slot](the-kernelet-abi.md#the-grant-and-the-direct-map).
The host supplies the mask for the page frame number (PFN) and the initial leaf flags at boot.
vOSTD combines them with the requested permissions.

*Unchanged from `vostd/src/mm/page_table.rs`: part of `map`.*

```rust
    let host = meta::to_host(frame.paddr());
    assert_eq!(host.0 as u64 & !abi::pte_pfn_mask(), 0);
    let value = with_permissions(host.0 as u64 | abi::leaf_mask(), prop.flags);
```

If the walk stops short of the last level (L1), `vm_alloc_page_tables` asks Linux to install the missing links.
Two cursors working in different 2 MiB regions can need the same upper-level table.
Linux's allocators serialize publication of that link and account for the table once.
vOSTD walks again, checks that the slot is empty and [transfers the frame reference](what-vostd-adds-on-top.md#who-holds-the-frame) to it.
Once the L1 table exists, the ordinary map path needs no host call.
The trusted code that selects the frame and writes its address is now vOSTD.

**Change permissions.** `protect_next` finds the next occupied leaf and applies the caller's operation to its flags.
Even an exclusive cursor shares the entry with the processor, which can set the accessed or dirty bit.
If the entry changes before the update, vOSTD recomputes the permissions from the latest value.

*Unchanged from `vostd/src/mm/page_table.rs`: part of `protect`.*

```rust
        let mut old = self.slot.load(Ordering::Relaxed);
        loop {
            let new = with_permissions(old, flags);
            match self
                .slot
                .compare_exchange_weak(old, new, Ordering::Release, Ordering::Relaxed)
            {
                Ok(_) => break,
                Err(cur) => old = cur,
            }
        }
```

**Unmap.** vOSTD atomically exchanges each occupied leaf for zero.
It keeps the removed frames alive until Linux has invalidated the old translations.
The next chapter follows [a batch of removed frames](what-vostd-adds-on-top.md#freeing-a-frame-a-copy-may-be-reading) through that point.

**Flush cached translations.** A processor can keep using a translation cached in its translation lookaside buffer (TLB) after the leaf changes.
For example, after write permission is removed, a cached writable translation could still let a thread write.
The caller of `protect_next` requests the necessary flushes. The cursor's flusher combines pending ranges into one covering range and dispatches any pending flush before unlocking on drop.
`vm_flush` calls Linux's `flush_tlb_mm_range` and waits for the required processors to invalidate their translations.

A cursor names its own space, even if another space is active. `TlbFlushOp::perform_on_current()` passes `KLET_SPACE_CURRENT` instead. A virtual interrupt can switch spaces under a guest preemption guard, so an id read in guest code could be stale by the time the service starts. The endovisor reads the calling vCPU's selection and takes a reference inside the service, where a guest interrupt cannot intervene. If no space is active, the call succeeds without flushing.

## Reclaiming page tables

A 2 MiB unmap can leave an entire L1 table empty.
After removing mappings from part of a space, vOSTD can ask Linux to reclaim the tables for any complete 2 MiB regions the unmap covered.
It calls `vm_free_empty_page_tables` only with virtual interrupts enabled because the service can sleep.
The exclusive cursor keeps other cursors out of those regions.
Linux takes the address-space write lock, verifies that each candidate table is empty, detaches it and flushes translations.

<div class="background">

**Linux: read-copy-update (RCU).** A reader can follow a pointer before a writer removes it and still be using the old object afterwards.
`call_rcu` delays a callback until earlier RCU readers have finished.
Here a Linux page-table walker can still hold a pointer to a detached L1 table, so Linux defers freeing the table page.

</div>

A full unmap leaves the table pages for destruction.
During `vm_destroy` the endovisor marks the slot dead and waits for outstanding service calls.
`kernelet_clear_pgtables` clears any remaining leaves, tears down the user page tables and forces a full flush.
This last sweep also handles forced sandbox shutdown, when the guest may never run its destructors.

## Faults

Suppose a tenant writes to a page the kernel proper intends to copy on write.
The processor finds a read-only entry and raises a page fault.
There is no Linux VMA to tell Linux what to do. The x86 fault path calls the carrier's `on_user_fault` hook before looking for one.

For an ordinary user fault in the active tenant space, the endovisor records the address and the processor's error code, which distinguishes a write from a read or instruction fetch.
It leaves exceptional faults and accesses outside this path to Linux.

*Unchanged from `endovisor/space.c`: part of `klet_on_user_fault`.*

```c
	c->exc_trap = X86_TRAP_PF;
	c->exc_addr = address;
	c->exc_error = error_code;
	c->exc_pending = true;
	set_thread_flag(TIF_NOTIFY_RESUME);
```

The [resume hook](into-user-mode-and-back.md#coming-back-by-an-exception) saves the registers of the faulting instruction and returns an exception from `user_run`.
The kernel proper can now copy the page, install a writable mapping and retry the instruction.

```mermaid
sequenceDiagram
    participant U as Tenant
    participant L as Linux
    participant E as Endovisor
    participant K as Kernel proper and vOSTD
    U->>L: Write to a read-only page
    L->>E: on_user_fault before VMA lookup
    E-->>L: Record the fault and request resume work
    L->>E: on_resume
    E->>K: Return an exception from user_run
    K->>K: Copy the frame and replace the mapping
    K->>E: user_run
    E->>L: Restore the user registers
    L->>U: Retry the write
```

A fault during a kernel copy takes [a different path](what-vostd-adds-on-top.md#copying-to-and-from-the-tenant).

## What the kernel proper's calls become

| Kernel proper | vOSTD | Endovisor and Linux |
|---|---|---|
| `VmSpace::new()` | Calls `vm_create` | Allocate an empty `mm` and publish its root |
| `cursor.map(frame, prop)` | Fill an empty slot and transfer the frame reference | Allocate missing tables on demand |
| `cursor.protect_next(len, op)` | Update one leaf atomically | No call for the edit itself |
| `cursor.unmap(len)` | Clear leaves and hold references through each flush | Flush translations and reclaim eligible empty tables |
| `flusher.dispatch_tlb_flush()` | Submit pending invalidations | Complete the shootdown synchronously |
| `vm_space.activate()` | Keep the selected space alive | Switch the carrier before publishing the ID |
| Last reference dropped | [Retire the space](what-vostd-adds-on-top.md#a-space-that-is-dropped-at-the-wrong-moment) | Tear down the tables on `vm_destroy` |

<div class="recap">

**Recap.** Linux owns the page-table pages and switches the carrier's address space. vOSTD owns the live leaf mappings. An ordinary tenant fault reaches the kernel proper before Linux looks for a VMA.

</div>
