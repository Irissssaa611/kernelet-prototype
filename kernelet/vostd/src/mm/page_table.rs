// SPDX-License-Identifier: MPL-2.0

//! Four-level x86-64 page tables shared with Linux.
//!
//! Linux installs the non-leaf links, including both roots under PTI.
//! Only vOSTD writes the leaves of a live tenant space. A cursor locks
//! every 2 MiB region it visits, including the corresponding L1 table.
//! Linux detaches empty L1 tables under an exclusive cursor and defers
//! their reuse until its own lockless readers have finished.

use core::sync::atomic::{AtomicU64, Ordering};

use super::{
    CachePolicy, HasPaddr, HostPaddr, MAX_USERSPACE_VADDR, PAGE_SIZE, PageFlags, PageProperty,
    UFrame, Vaddr,
    backend::{AllocationMode, Backend},
    frame::meta,
    host_paddr_to_vaddr,
};
use crate::abi;

// Linux v6.16, arch/x86/include/asm/pgtable_types.h.
mod pte {
    pub(super) const PRESENT: u64 = 1 << 0;
    pub(super) const WRITE: u64 = 1 << 1;
    pub(super) const USER: u64 = 1 << 2;
    pub(super) const ACCESSED: u64 = 1 << 5;
    pub(super) const DIRTY: u64 = 1 << 6;
    pub(super) const HUGE: u64 = 1 << 7;
    pub(super) const PROTNONE: u64 = 1 << 8;
    pub(super) const SPECIAL: u64 = 1 << 9;
    pub(super) const DEVMAP: u64 = 1 << 57;
    pub(super) const SAVED_DIRTY: u64 = 1 << 58;
    pub(super) const NO_EXECUTE: u64 = 1 << 63;
}

const NR_LEVELS: u32 = 4;
// Keep the same lower bound as the endovisor's KLET_WINDOW_START.
const USER_START: Vaddr = 0x1_0000;

fn index(va: Vaddr, level: u32) -> usize {
    (va >> (12 + 9 * (level - 1))) & 0x1ff
}

fn level_size(level: u32) -> usize {
    1usize << (12 + 9 * (level - 1))
}

/// Borrows a page-table slot from the direct map.
///
/// # Safety
///
/// The caller must keep the table at `node` live for `'a` (for example via
/// the cursor's range lock or exclusive teardown ownership).
#[inline(always)]
unsafe fn entry<'a>(node: HostPaddr, idx: usize) -> &'a AtomicU64 {
    debug_assert!(idx < 512);
    // SAFETY:
    // 1. The pinned root and present non-leaf links identify table pages.
    // 2. The caller guarantees the table stays live for `'a`.
    // 3. Each aligned table has 512 slots and `idx < 512`.
    unsafe { &*(host_paddr_to_vaddr(node) as *const AtomicU64).add(idx) }
}

fn physical_address(e: u64) -> HostPaddr {
    HostPaddr((e & abi::pte_pfn_mask()) as usize)
}

/// Returns the child table referenced by a non-leaf entry at levels `2..=4`.
///
/// Requires `pte::PRESENT` and `pte::USER` with `pte::HUGE` clear. Under PTI
/// the kernel's copy of a user PGD entry carries `NO_EXECUTE`
/// (`arch/x86/mm/pti.c:157-159`), so permissions are taken from the leaf only.
#[inline(always)]
fn child(e: u64) -> Option<HostPaddr> {
    if e & (pte::PRESENT | pte::USER | pte::HUGE) != pte::PRESENT | pte::USER {
        None
    } else {
        Some(physical_address(e))
    }
}

/// A resident frame, including one currently protected with `PROT_NONE`.
#[derive(Clone, Copy, Debug)]
pub(super) struct Leaf {
    pub(super) host_paddr: HostPaddr,
    pub(super) flags: PageFlags,
}

// Match Linux's x86 pte_none(). Knights Landing can leave stray A/D bits
// in a slot after another CPU has cleared it (erratum KNL4).
fn is_empty(e: u64) -> bool {
    e & !(pte::ACCESSED | pte::DIRTY) == 0
}

fn leaf_of(e: u64) -> Option<Leaf> {
    if is_empty(e) {
        return None;
    }
    let readable = e & pte::PRESENT != 0;
    let access = if readable {
        pte::PRESENT | pte::USER
    } else {
        pte::PROTNONE
    };
    assert_eq!(
        e & (pte::PRESENT | pte::USER | pte::PROTNONE | pte::SPECIAL | pte::DEVMAP),
        access | pte::SPECIAL,
    );
    let mut flags = PageFlags::empty();
    flags.set(PageFlags::R, readable);
    if e & pte::WRITE != 0 {
        flags |= PageFlags::W;
    }
    if e & pte::NO_EXECUTE == 0 {
        flags |= PageFlags::X;
    }
    if e & pte::ACCESSED != 0 {
        flags |= PageFlags::ACCESSED;
    }
    if e & (pte::DIRTY | pte::SAVED_DIRTY) != 0 {
        flags |= PageFlags::DIRTY;
    }
    Some(Leaf {
        // Linux's pte_pfn() undoes the PFN inversion for PROT_NONE.
        host_paddr: physical_address(if readable { e } else { !e }),
        flags,
    })
}

pub(super) fn leaf_table(root: HostPaddr, va: Vaddr) -> Option<HostPaddr> {
    if root.0 == 0 || va >= MAX_USERSPACE_VADDR {
        return None;
    }
    let mut node = root;
    for level in (2..=NR_LEVELS).rev() {
        // SAFETY: The caller holds the range lock or exclusive teardown access.
        let slot = unsafe { entry(node, index(va, level)) };
        node = child(slot.load(Ordering::Acquire))?;
    }
    Some(node)
}

/// Returns the mapped leaf under the cursor's range lock.
#[inline]
pub(super) fn walk(root: HostPaddr, va: Vaddr) -> Option<Leaf> {
    let table = leaf_table(root, va)?;
    // SAFETY: The caller holds the range lock, keeping `table` live for this load.
    leaf_of(unsafe { entry(table, index(va, 1)) }.load(Ordering::Acquire))
}

// A read-only hardware-dirty entry would encode a shadow stack on x86.
// Linux keeps its dirty state in a software bit until write access returns.
fn with_permissions(old: u64, flags: PageFlags) -> u64 {
    let dirty = pte::DIRTY | pte::SAVED_DIRTY;
    let mut new = old & !(pte::WRITE | pte::NO_EXECUTE | dirty);
    // Like Linux's flip_protnone_guard(), invert only the PFN on a
    // transition. The slot still owns its frame while access is disabled.
    if flags.contains(PageFlags::R) != (old & pte::PRESENT != 0) {
        new ^= abi::pte_pfn_mask() | pte::PRESENT | pte::USER | pte::PROTNONE;
    }
    let writable = flags.contains(PageFlags::W);
    if writable {
        new |= pte::WRITE;
    }
    if !flags.contains(PageFlags::X) {
        new |= pte::NO_EXECUTE;
    }
    if flags.contains(PageFlags::ACCESSED) {
        new |= pte::ACCESSED;
    }
    if old & dirty != 0 || flags.contains(PageFlags::DIRTY) {
        new |= if writable {
            pte::DIRTY
        } else {
            pte::SAVED_DIRTY
        };
    }
    new
}

/// Transfers the frame reference to an empty slot under the exclusive cursor.
pub(super) fn map(
    backend: &Backend,
    va: Vaddr,
    frame: UFrame,
    prop: PageProperty,
    mode: AllocationMode,
) {
    assert!((USER_START..MAX_USERSPACE_VADDR).contains(&va) && va.is_multiple_of(PAGE_SIZE));
    assert_eq!(prop.cache, CachePolicy::Writeback);
    let host = meta::to_host(frame.paddr());
    assert_eq!(host.0 as u64 & !abi::pte_pfn_mask(), 0);
    let value = with_permissions(host.0 as u64 | abi::leaf_mask(), prop.flags);
    let root = backend.root();
    let table = if mode == AllocationMode::Normal
        && let Some(table) = leaf_table(root, va)
    {
        table
    } else {
        backend.alloc_page_tables(va, mode);
        leaf_table(root, va).expect("missing L1 after vm_alloc_page_tables")
    };
    // SAFETY: The exclusive cursor keeps `table` live throughout this map.
    let slot = unsafe { entry(table, index(va, 1)) };
    assert!(
        is_empty(slot.load(Ordering::Relaxed)),
        "occupied PTE at {va:#x}"
    );
    backend.mark_mapped();
    slot.store(value, Ordering::Release);
    let _ = frame.into_raw();
    if let Some(stats) = abi::mem_stats() {
        stats.maps.fetch_add(1, Ordering::Relaxed);
    }
}

/// An occupied L1 slot borrowed within a cursor's range.
pub(super) struct MappedEntry<'a> {
    slot: &'a AtomicU64,
    leaf: Leaf,
}

impl MappedEntry<'_> {
    pub(super) fn snapshot(&self) -> Leaf {
        self.leaf
    }

    /// Updates permissions with a compare-exchange loop so concurrent hardware
    /// updates to accessed or dirty bits between load and store are preserved.
    pub(super) fn protect(self, flags: PageFlags) {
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
        if let Some(stats) = abi::mem_stats() {
            stats.protects.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Transfers the mapping's frame reference to the exclusive cursor.
    pub(super) fn take(self) -> Leaf {
        leaf_of(self.slot.swap(0, Ordering::AcqRel)).expect("missing mapping")
    }
}

/// The first occupied leaf in `[va, end)`, skipping absent subtrees whole.
pub(super) fn next_mapped(root: HostPaddr, va: Vaddr, end: Vaddr) -> Option<Vaddr> {
    let mut found = None;
    for_each_mapped_until(root, va, end, &mut |v, _| {
        found = Some(v);
        false
    });
    found
}

/// Visits mapped leaves in address order until the callback returns false.
pub(super) fn for_each_mapped_until(
    root: HostPaddr,
    va: Vaddr,
    end: Vaddr,
    f: &mut dyn FnMut(Vaddr, MappedEntry<'_>) -> bool,
) {
    if root.0 == 0 || va >= end {
        return;
    }
    debug_assert!(end <= MAX_USERSPACE_VADDR);
    visit(root, NR_LEVELS, 0, va, end, f);
}

/// Visits the part of `[va, end)` the table at `node` (covering from `base`)
/// maps. Returns false to stop.
fn visit(
    node: HostPaddr,
    level: u32,
    base: Vaddr,
    va: Vaddr,
    end: Vaddr,
    f: &mut dyn FnMut(Vaddr, MappedEntry<'_>) -> bool,
) -> bool {
    let size = level_size(level);
    let first = if va > base { (va - base) / size } else { 0 };
    let last = core::cmp::min(512, (end - base).div_ceil(size));
    for idx in first..last {
        let slot = base + idx * size;
        if slot >= end {
            break;
        }
        // SAFETY: The enclosing cursor or teardown keeps `node` live during the visit.
        let ptr = unsafe { entry(node, idx) };
        let e = ptr.load(Ordering::Acquire);
        if level == 1 {
            if slot >= va
                && let Some(leaf) = leaf_of(e)
                && !f(slot, MappedEntry { slot: ptr, leaf })
            {
                return false;
            }
        } else if let Some(next) = child(e)
            && !visit(next, level - 1, slot, va, end, f)
        {
            return false;
        }
    }
    true
}
