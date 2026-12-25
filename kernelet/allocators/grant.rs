// SPDX-License-Identifier: MPL-2.0

//! OSDK frame allocation over the backed pages shared by all vCPUs.

use core::alloc::Layout;

use ostd::{
    cpu::{self, PinCurrentCpu},
    cpu_local, irq,
    mm::{
        PAGE_SIZE, Paddr,
        frame::{GlobalFrameAllocator, allocator},
    },
    sync::{LocalIrqDisabled, SpinLock},
    util::id_set::Id,
};

use crate::{cache::LocalAllocator, pools};

/// Allocates data pages from the sandbox's buddy pools.
pub struct FrameAllocator;

// Keep balloon transfers out of the allocation path that triggers growth.
struct Buddy;

impl GlobalFrameAllocator for FrameAllocator {
    fn alloc(&self, layout: Layout) -> Option<Paddr> {
        allocator::balloon_allocator().alloc(layout)
    }

    fn dealloc(&self, addr: Paddr, size: usize) {
        allocator::balloon_allocator().dealloc(addr, size);
    }

    fn add_free_memory(&self, addr: Paddr, size: usize) {
        allocator::register_buddy(&Buddy);
        allocator::balloon_allocator().add_free_memory(addr, size);
    }
}

// Keep adjacent vCPUs' local allocators on separate cache lines.
#[repr(align(64))]
struct Local(SpinLock<LocalAllocator, LocalIrqDisabled>);

cpu_local! {
    static LOCAL: Local = Local(SpinLock::new(LocalAllocator::new()));
}

impl GlobalFrameAllocator for Buddy {
    fn alloc(&self, layout: Layout) -> Option<Paddr> {
        let size = layout.size();
        if size == 0 || !size.is_multiple_of(PAGE_SIZE) {
            return None;
        }

        let guard = irq::disable_local();
        let addr = LOCAL.get_with(&guard).0.lock().alloc(layout);
        addr.or_else(|| reclaim_and_alloc(&guard, layout))
    }

    fn dealloc(&self, addr: Paddr, size: usize) {
        let guard = irq::disable_local();
        LOCAL.get_with(&guard).0.lock().dealloc(addr, size);
    }

    fn add_free_memory(&self, addr: Paddr, size: usize) {
        pools::add_free_memory(addr, size);
    }
}

/// Reassemble free runs even if their pages are cached by idle vCPUs.
///
/// Enter with no pool locks.
/// Take local locks in ascending CPU order before the global pool.
/// Keep them through the retry so no peer can refill.
#[cold]
fn reclaim_and_alloc(guard: &irq::DisabledLocalIrqGuard, layout: Layout) -> Option<Paddr> {
    let mut locals = [const { None }; cpu::MAX_CPUS];
    for cpu in cpu::all_cpus() {
        locals[cpu.as_usize()] = Some(LOCAL.get_on_cpu(cpu).0.lock());
    }
    // A cached three-page run can satisfy the request even when there
    // is no aligned four-page buddy from which to carve it.
    for local in locals.iter_mut().flatten() {
        if let Some(addr) = local.alloc(layout) {
            return Some(addr);
        }
    }
    for local in locals.iter_mut().flatten() {
        local.drain();
    }
    locals[guard.current_cpu().as_usize()]
        .as_mut()
        .unwrap()
        .alloc(layout)
}
