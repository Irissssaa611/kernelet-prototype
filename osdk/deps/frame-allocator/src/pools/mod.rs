// SPDX-License-Identifier: MPL-2.0

//! Callers provide exclusive access to their local buddy pool. Allocation
//! and release balance it against the global pool, locking only as needed.
//! Draining bypasses balancing to reunite free buddies before a retry.

mod balancing;

use core::{
    alloc::Layout,
    sync::atomic::{AtomicUsize, Ordering},
};

use ostd::{
    mm::Paddr,
    sync::{LocalIrqDisabled, SpinLock, SpinLockGuard},
};

use crate::{
    chunk::{self, BuddyOrder},
    set::BuddySet,
};

/// The global free buddies.
static GLOBAL_POOL: SpinLock<BuddySet<MAX_BUDDY_ORDER>, LocalIrqDisabled> =
    SpinLock::new(BuddySet::new_empty());
/// A snapshot of the total size of the global free buddies, not precise.
static GLOBAL_POOL_SIZE: AtomicUsize = AtomicUsize::new(0);

pub(super) type LocalPool = BuddySet<MAX_LOCAL_BUDDY_ORDER>;

/// Maximum supported order of the buddy system.
///
/// i.e., it is the number of classes of free blocks. It determines the
/// maximum size of each allocation.
///
/// A maximum buddy order of 32 supports up to 4KiB*2^31 = 8 TiB of chunks.
const MAX_BUDDY_ORDER: BuddyOrder = 32;

/// Maximum supported order of the buddy system for CPU-local buddy system.
///
/// Since large blocks are rarely allocated, caching such blocks will lead
/// to much fragmentation.
///
/// Lock guards are also allocated on stack. We can limit the stack usage
/// for common paths in this way.
///
/// A maximum local buddy order of 18 supports up to 4KiB*2^17 = 512 MiB of
/// chunks.
const MAX_LOCAL_BUDDY_ORDER: BuddyOrder = 18;

pub(super) fn alloc(local_pool: &mut LocalPool, layout: Layout) -> Option<Paddr> {
    let mut global_pool = OnDemandGlobalLock::new();

    let size_order = chunk::greater_order_of(layout.size());
    let align_order = chunk::greater_order_of(layout.align());
    let order = size_order.max(align_order);

    let mut chunk_addr = None;

    if order < MAX_LOCAL_BUDDY_ORDER {
        chunk_addr = local_pool.alloc_chunk(order);
    }

    // Fall back to the global free lists if the local free lists are empty.
    if chunk_addr.is_none() {
        chunk_addr = global_pool.get().alloc_chunk(order);
    }
    let chunk_addr = chunk_addr?;

    // If the alignment order is larger than the size order, we need to split
    // the chunk and return the rest part back to the free lists.
    let allocated_size = chunk::size_of_order(order);
    if allocated_size > layout.size() {
        do_dealloc(
            local_pool,
            &mut global_pool,
            [(chunk_addr + layout.size(), allocated_size - layout.size())].into_iter(),
        );
    }

    balancing::balance(local_pool, &mut global_pool);

    Some(chunk_addr)
}

pub(super) fn dealloc(local_pool: &mut LocalPool, segments: impl Iterator<Item = (Paddr, usize)>) {
    let mut global_pool = OnDemandGlobalLock::new();

    do_dealloc(local_pool, &mut global_pool, segments);

    balancing::balance(local_pool, &mut global_pool);
}

pub(super) fn add_free_memory(addr: Paddr, size: usize) {
    let mut global_pool = OnDemandGlobalLock::new();

    chunk::split_to_chunks(addr, size).for_each(|(addr, order)| {
        global_pool.get().insert_chunk(addr, order);
    });
}

/// Coalesce free memory across pools without refilling the local pool.
pub(super) fn drain(local: &mut LocalPool, segments: impl Iterator<Item = (Paddr, usize)>) {
    let mut global = OnDemandGlobalLock::new();
    for (addr, size) in segments {
        for (base, order) in chunk::split_to_chunks(addr, size) {
            global.get().insert_chunk(base, order);
        }
    }
    // Largest first, so removing a chunk never splits a larger one.
    for order in (0..MAX_LOCAL_BUDDY_ORDER).rev() {
        while let Some(addr) = local.alloc_chunk(order) {
            global.get().insert_chunk(addr, order);
        }
    }
}

fn do_dealloc(
    local_pool: &mut LocalPool,
    global_pool: &mut OnDemandGlobalLock,
    segments: impl Iterator<Item = (Paddr, usize)>,
) {
    segments.for_each(|(addr, size)| {
        chunk::split_to_chunks(addr, size).for_each(|(addr, order)| {
            if order >= MAX_LOCAL_BUDDY_ORDER {
                global_pool.get().insert_chunk(addr, order);
            } else {
                local_pool.insert_chunk(addr, order);
            }
        });
    });
}

type GlobalLockGuard = SpinLockGuard<'static, BuddySet<MAX_BUDDY_ORDER>, LocalIrqDisabled>;

/// An on-demand guard that locks the global pool when needed.
///
/// It helps to avoid unnecessarily locking the global pool, and also avoids
/// repeatedly locking the global pool when it is needed multiple times.
struct OnDemandGlobalLock {
    guard: Option<GlobalLockGuard>,
}

impl OnDemandGlobalLock {
    fn new() -> Self {
        Self { guard: None }
    }

    fn get(&mut self) -> &mut GlobalLockGuard {
        self.guard.get_or_insert_with(|| GLOBAL_POOL.lock())
    }

    /// Returns the size of the global pool.
    ///
    /// If the global pool is locked, returns the actual size of the global pool.
    /// Otherwise, returns the last snapshot of the global pool size by loading
    /// [`GLOBAL_POOL_SIZE`].
    fn get_global_size(&self) -> usize {
        if let Some(guard) = self.guard.as_ref() {
            guard.total_size()
        } else {
            GLOBAL_POOL_SIZE.load(Ordering::Relaxed)
        }
    }
}

impl Drop for OnDemandGlobalLock {
    fn drop(&mut self) {
        // Updates [`GLOBAL_POOL_SIZE`] if the global pool is locked.
        if let Some(guard) = self.guard.as_ref() {
            GLOBAL_POOL_SIZE.store(guard.total_size(), Ordering::Relaxed);
        }
    }
}
