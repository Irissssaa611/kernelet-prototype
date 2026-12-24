// SPDX-License-Identifier: MPL-2.0

//! What a `VmSpace` is made of: a Linux address space the endovisor made,
//! named by an id. Every change to it is a `vm_*` service; vOSTD only reads
//! its page table, through the direct map ([`super::page_table`]).
//!
//! A host memory service can sleep while the caller retains its guest spin
//! locks and preemption guards. Sleeping memory services require virtual
//! interrupts to be enabled.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use super::{HasPaddr, HostPaddr, Paddr, UFrame, Vaddr, frame::meta};
use crate::{abi, abi::svc, sync::r2};

/// `vm_map` cannot fail on the tree (`vm_space.rs:365`): a page-table page
/// that cannot be allocated is a kernel panic there, and here it ends the
/// kernelet the same way.
#[cold]
fn map_failed(va: Vaddr, paddr: Paddr, err: i64) -> ! {
    let what = match -err {
        abi::KLET_INVALID => {
            "the slot is not empty (a vOSTD bug: the range lock should exclude it)"
        }
        abi::KLET_NOT_OWNED => "the frame is not this kernelet's",
        abi::KLET_LIMIT => "no page-table page could be allocated",
        _ => "an unexpected error",
    };
    panic!(
        "map of {:#x} at {:#x} failed with {}: {}",
        paddr, va, err, what
    );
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
    // A complete unmap holds all stripes. A later insertion invalidates
    // the proof before publishing any PTE, including on a short batch.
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
    /// `vm_create`: a Linux address space with its one area.
    pub(crate) fn new() -> Self {
        sleeping("vm_create");
        // SAFETY: the service makes a Linux address space and touches nothing
        // of the kernelet's.
        let id = unsafe { (svc().vm_create)() };
        assert!(id > 0, "vm_create failed with {}", id);
        Self {
            cleared: AtomicBool::new(false),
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

    /// Maps one frame. Ends the kernelet if the host cannot.
    pub(super) fn map(&self, va: Vaddr, frame: &UFrame, prot: u32) {
        let paddr = frame.paddr();
        let (host, index) = meta::to_host(paddr);
        sleeping("vm_map");
        self.cleared.store(false, Ordering::Relaxed);
        // SAFETY: The caller retains the frame until the host checks the
        // physical address against its private grant array and maps the page.
        let r = unsafe { (svc().vm_map)(self.id, va as u64, host.0 as u64, prot, index as u64) };
        if r < 0 {
            map_failed(va, paddr, r);
        }
    }

    /// Returns the number of frames installed before the first failure.
    pub(super) fn map_batch(&self, entries: &[abi::VmPage], prot: u32) -> usize {
        sleeping("vm_map_batch");
        assert!(!entries.is_empty() && entries.len() <= abi::VM_BATCH_MAX);
        self.cleared.store(false, Ordering::Relaxed);
        // SAFETY: The request and its frames live through this synchronous call.
        // The host checks each address and grant before installing any entries.
        let done =
            unsafe { (svc().vm_map_batch)(self.id, entries.as_ptr(), entries.len() as u64, prot) };
        if done < 0 {
            return 0;
        }
        assert!(done as usize <= entries.len());
        done as usize
    }

    /// Exchanges a known present frame and synchronously invalidates its TLB entry.
    pub(crate) fn replace(&self, va: Vaddr, old: HostPaddr, new: Paddr, prot: u32) {
        sleeping("vm_replace");
        // SAFETY: the cursor pins both frames. The host validates the new
        // grant and compares the old PFN under the PTE lock before committing.
        let r = unsafe {
            (svc().vm_replace)(
                self.id,
                va as u64,
                old.0 as u64,
                meta::to_host(new).1 as u64,
                prot,
            )
        };
        assert_eq!(r, 0, "vm_replace({:#x}) failed with {}", va, r);
    }

    /// Returns the mappings removed by the host and whether it cleared the range.
    ///
    /// # Safety
    ///
    /// Exclude all other operations on this space until the slice is consumed.
    /// Release each reported mapping's reference exactly once after a grace period.
    pub(super) unsafe fn collect(&self) -> (&[usize], bool) {
        sleeping("vm_collect");
        // SAFETY: The caller pins the space and excludes another collection.
        // A null response leaves all entries intact.
        let Some(report) = (unsafe { (svc().vm_collect)(self.id).as_ref() }) else {
            return (&[], false);
        };
        let complete = report.more == 0;
        self.cleared.store(complete, Ordering::Relaxed);
        (&report.pages[..report.count], complete)
    }

    /// Clears and flushes. The count of what it cleared is the caller's, from
    /// its own walk: `zap_vma_ptes()` reports none.
    pub(crate) fn unmap(&self, va: Vaddr, len: usize) {
        sleeping("vm_unmap");
        // SAFETY: the service clears entries of this kernelet's space.
        let r = unsafe { (svc().vm_unmap)(self.id, va as u64, len as u64) };
        assert!(r >= 0, "vm_unmap({:#x}, {:#x}) failed with {}", va, len, r);
        if va == 0 && len == super::MAX_USERSPACE_VADDR {
            self.cleared.store(true, Ordering::Relaxed);
        }
    }

    // Only queried after the last VmSpace owner has gone. The full-range
    // cursor and the retire queue provide the required synchronization.
    pub(super) fn was_cleared(&self) -> bool {
        self.cleared.load(Ordering::Relaxed)
    }

    /// Rewrites one present entry. Not flushed.
    pub(crate) fn protect(&self, va: Vaddr, prot: u32) {
        sleeping("vm_protect");
        // SAFETY: as above.
        let r = unsafe { (svc().vm_protect)(self.id, va as u64, prot) };
        assert!(r == 1, "vm_protect({:#x}) failed with {}", va, r);
    }

    /// Write-protect and copy a bounded set of parent PTEs.
    pub(crate) fn copy_batch(&self, src: &Self, entries: &[abi::VmPage]) -> usize {
        if entries.is_empty() {
            return 0;
        }
        sleeping("vm_copy_batch");
        self.cleared.store(false, Ordering::Relaxed);
        assert!(entries.len() <= abi::VM_BATCH_MAX);
        // SAFETY: the immutable slice and both spaces remain live for the
        // synchronous call. The caller owns the locks and cloned references.
        let done = unsafe {
            (svc().vm_copy_batch)(self.id, entries.as_ptr(), entries.len() as u64, src.id)
        };
        assert!(done >= 0, "vm_copy_batch failed with {}", done);
        assert!(done as usize <= entries.len());
        done as usize
    }

    /// `len == usize::MAX`: everything. Never sleeps.
    pub(crate) fn flush(&self, va: Vaddr, len: usize) {
        Self::flush_space(self.id, va, len);
    }

    /// Resolve the target inside the service, where a guest IRQ cannot
    /// replace the active space between selecting it and taking a reference.
    pub(crate) fn flush_current(va: Vaddr, len: usize) {
        Self::flush_space(abi::KLET_SPACE_CURRENT, va, len);
    }

    fn flush_space(space: u64, va: Vaddr, len: usize) {
        let len = if len == usize::MAX {
            u64::MAX
        } else {
            len as u64
        };
        // SAFETY: a TLB flush of this kernelet's space.
        let r = unsafe { (svc().vm_flush)(space, va as u64, len) };
        assert!(r == 0, "vm_flush failed with {}", r);
    }

    /// Makes this the space the current virtual CPU's carrier adopts on its
    /// way to user mode. Never sleeps.
    pub(crate) fn activate(&self) {
        // SAFETY: records the vCPU's current space.
        let r = unsafe { (svc().vm_activate)(self.id) };
        assert!(r == 0, "vm_activate failed with {}", r);
    }

    /// The range lock's slow path: returns when word `stripe` may have
    /// changed.
    pub(crate) fn wait(&self, stripe: usize, expected: u64) {
        sleeping("vm_wait");
        // SAFETY: names a word of this space's record by index.
        let r = unsafe { (svc().vm_wait)(self.id, stripe as u32, expected) };
        assert!(r == 0, "vm_wait failed with {}", r);
    }

    /// Wakes the waiters of word `stripe`. Never sleeps.
    pub(crate) fn wake(&self, stripe: usize) {
        // SAFETY: as above.
        let r = unsafe { (svc().vm_wake)(self.id, stripe as u32) };
        assert!(r == 0, "vm_wake failed with {}", r);
    }

    /// `vm_destroy`: gives the endovisor's reference on the address space back.
    pub(crate) fn destroy(self) {
        sleeping("vm_destroy");
        // SAFETY: the space has no cursor, no mapping and no frame left.
        let r = unsafe { (svc().vm_destroy)(self.id) };
        assert!(r == 0, "vm_destroy failed with {}", r);
    }
}
