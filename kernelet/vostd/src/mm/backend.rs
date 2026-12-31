// SPDX-License-Identifier: MPL-2.0

//! Linux services for the address space of a `VmSpace`.
//!
//! Linux owns the table pages and performs synchronous TLB shootdowns.
//! vOSTD edits leaf entries locally in [`super::page_table`].
//!
//! A host memory service can sleep while the caller retains its guest spin
//! locks and preemption guards. Sleeping memory services require virtual
//! interrupts to be enabled.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{HostPaddr, Vaddr, tlb::TlbFlushOpKind};
use crate::{abi, sync::r2};

/// The contention test requests a delay even for an existing table.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum AllocationMode {
    Normal,
    DelayForTest,
}

/// Every sleeping service's stub: the sleeping contract's assertion, and then
/// a drain point for the retire list if the caller holds no guard (see
/// [`crate::mm::vm_space::retire`]).
#[inline]
#[track_caller]
fn sleeping(name: &str) {
    r2::assert_irqs_enabled(name);
    crate::mm::vm_space::retire::drain_if_safe();
}

/// One Linux-native address space: its id and its shared record.
pub(crate) struct Backend {
    // A complete unmap holds all stripes. A later insertion clears this flag
    // before publishing any leaf PTE.
    cleared: AtomicBool,
    id: u64,
    rec: &'static abi::SpaceRec,
}

impl core::fmt::Debug for Backend {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Space({})", self.id)
    }
}

impl Backend {
    /// Creates an empty Linux address space with no VMAs.
    pub(super) fn new() -> Self {
        sleeping("vm_create");
        // SAFETY: the service makes a Linux address space and touches nothing
        // of the kernelet's.
        let id = unsafe { (abi::svc().vm_create)() };
        assert!(id > 0, "vm_create failed with {}", id);
        Self {
            cleared: AtomicBool::new(true),
            id: id as u64,
            rec: abi::space_rec(id as u64),
        }
    }

    /// The physical address of Linux's `mm->pgd`.
    #[inline]
    pub(crate) fn root(&self) -> HostPaddr {
        HostPaddr(self.rec.root_paddr.load(Ordering::Relaxed) as usize)
    }

    #[inline]
    pub(crate) fn is_active(&self) -> bool {
        crate::arch::mm::is_current_space(self.id)
    }

    /// The range lock's words, in the space's shared record.
    pub(crate) fn words(&self) -> &[AtomicU64; abi::SPACE_LOCK_WORDS] {
        &self.rec.lock
    }

    /// Asks Linux to install any missing links down to the L1 table.
    pub(super) fn alloc_page_tables(&self, va: Vaddr, mode: AllocationMode) {
        sleeping("vm_alloc_page_tables");
        let delay = u64::from(mode == AllocationMode::DelayForTest);
        // SAFETY: The exclusive cursor pins this space and covers the page.
        let result = unsafe { (abi::svc().vm_alloc_page_tables)(self.id, va as u64, delay) };
        assert_eq!(result, 0, "vm_alloc_page_tables failed with {result}");
    }

    pub(super) fn mark_mapped(&self) {
        if self.cleared.load(Ordering::Relaxed) {
            self.cleared.store(false, Ordering::Relaxed);
        }
    }

    pub(super) fn mark_cleared(&self) {
        self.cleared.store(true, Ordering::Relaxed);
    }

    // Only queried after the last VmSpace owner has gone. The full-range
    // cursor and the retire queue provide the required synchronization.
    pub(super) fn was_cleared(&self) -> bool {
        self.cleared.load(Ordering::Relaxed)
    }

    /// Detaches empty L1 tables for whole regions under the exclusive cursor.
    pub(super) fn free_empty_page_tables(&self, start: Vaddr, end: Vaddr) {
        sleeping("vm_free_empty_page_tables");
        // SAFETY: The cursor excludes all other cursors in these regions.
        // Linux flushes the translations and defers reuse for its own readers.
        let result =
            unsafe { (abi::svc().vm_free_empty_page_tables)(self.id, start as u64, end as u64) };
        assert_eq!(result, 0, "vm_free_empty_page_tables failed with {result}");
    }

    /// Synchronously invalidates the specified TLB entries. Never sleeps.
    pub(crate) fn flush(&self, op: &TlbFlushOpKind) {
        Self::flush_space(self.id, op);
    }

    /// Resolve the target inside the service, where a guest IRQ cannot
    /// replace the active space between selecting it and taking a reference.
    pub(crate) fn flush_current(op: &TlbFlushOpKind) {
        Self::flush_space(abi::KLET_SPACE_CURRENT, op);
    }

    fn flush_space(space: u64, op: &TlbFlushOpKind) {
        let (va, len) = match op {
            TlbFlushOpKind::All => (0, u64::MAX),
            TlbFlushOpKind::Range(range) => (range.start as u64, range.len() as u64),
        };
        // SAFETY: a TLB flush of this kernelet's space.
        let r = unsafe { (abi::svc().vm_flush)(space, va, len) };
        assert!(r == 0, "vm_flush failed with {}", r);
    }

    /// Activates the space on this carrier before returning to vOSTD.
    pub(crate) fn activate(&self) {
        // SAFETY: The caller retains the space across the switch.
        let r = unsafe { (abi::svc().vm_activate)(self.id) };
        assert!(r == 0, "vm_activate failed with {}", r);
    }

    /// The range lock's slow path: returns when word `stripe` may have
    /// changed.
    pub(crate) fn wait(&self, stripe: usize, expected: u64) {
        sleeping("vm_wait");
        // SAFETY: names a word of this space's record by index.
        let r = unsafe { (abi::svc().vm_wait)(self.id, stripe as u32, expected) };
        assert!(r == 0, "vm_wait failed with {}", r);
    }

    /// Wakes the waiters of word `stripe`. Never sleeps.
    pub(crate) fn wake(&self, stripe: usize) {
        // SAFETY: as above.
        let r = unsafe { (abi::svc().vm_wake)(self.id, stripe as u32) };
        assert!(r == 0, "vm_wake failed with {}", r);
    }

    /// `vm_destroy`: gives the endovisor's reference on the address space back.
    pub(crate) fn destroy(self) {
        sleeping("vm_destroy");
        // SAFETY: the space has no cursor, no mapping and no frame left.
        let r = unsafe { (abi::svc().vm_destroy)(self.id) };
        assert!(r == 0, "vm_destroy failed with {}", r);
    }
}
