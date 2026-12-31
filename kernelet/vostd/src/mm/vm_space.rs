// SPDX-License-Identifier: MPL-2.0

//! Virtual memory space management.
//!
//! Each `VmSpace` owns a Linux address space without VMAs. Linux supplies
//! the page tables, and vOSTD updates their leaves through the direct map.
//!
//! What vOSTD adds on top of the host's page table:
//!
//! - the **range lock** that the tree's cursor gets from its page-table node
//!   locks, and that the kernel proper relies on: 64-bit words striped by
//!   2 MiB region, `CursorMut` exclusive and `Cursor` shared, one
//!   compare-and-swap uncontended and `vm_wait`/`vm_wake` when contended;
//! - frame references held by the entries, including `PROT_NONE` mappings
//!   (`into_raw` after a successful map,
//!   `from_raw` when an unmap reads the entry back), and their release after
//!   the synchronous TLB flush;
//! - the **retire list** of dropped spaces, drained where sleeping is
//!   allowed, because the last reference can go inside the post-schedule
//!   handler with interrupts off.

use alloc::{boxed::Box, sync::Arc};
use core::{
    cell::Cell,
    ops::Range,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering},
};

use super::{
    CachePolicy, HostPaddr, MAX_USERSPACE_VADDR, PAGE_SIZE, PageFlags, PageProperty, UFrame, Vaddr,
    backend::{AllocationMode, Backend},
    frame::{FrameRef, meta, untyped::AnyUFrameMeta},
    io::{Fallible, VmReader, VmWriter},
    is_in_user_space, page_table,
    tlb::{FlushTarget, TlbFlushOpKind, TlbFlusher},
};
use crate::{
    Error, abi,
    irq::DisabledLocalIrqGuard,
    prelude::Result,
    task::{DisabledPreemptGuard, atomic_mode::AsAtomicModeGuard, disable_preempt},
};

// ---------------------------------------------------------------------------
// The test hook and the counters (read through `crate::klet`)
// ---------------------------------------------------------------------------

/// Forces the contended-cursor test to sleep in `vm_alloc_page_tables` even when
/// the table already exists.
pub(crate) static MAP_TEST_SLEEP: AtomicBool = AtomicBool::new(false);

pub(crate) static LOCK_CAS_RETRIES: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOCK_WAITS: AtomicU64 = AtomicU64::new(0);
pub(crate) static RETIRED: AtomicU64 = AtomicU64::new(0);
pub(crate) static DRAINED: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// The range lock
// ---------------------------------------------------------------------------

const WRITER: u64 = 1 << 63;
const WAITERS: u64 = 1 << 62;
/// New readers defer to a waiting writer, so that a writer cannot starve.
const WRITER_WAITING: u64 = 1 << 61;
const READERS: u64 = WRITER_WAITING - 1;
const L1_REGION_SHIFT: usize = 21; // 2 MiB
const L1_REGION_SIZE: usize = 1 << L1_REGION_SHIFT;
const UNMAP_BATCH_PAGES: usize = 64; // 512 bytes on the fixed task stack
const STRIPE_SHIFT: usize = L1_REGION_SHIFT;
const NR_WORDS: usize = abi::SPACE_LOCK_WORDS;

/// The distinct words a range covers, as a bit mask. A 2 MiB region maps to a
/// word by its index modulo the array, so regions alias; the words are taken
/// in ascending *word* order, which is a total order, where ascending address
/// order with aliasing is not.
fn stripe_mask(range: &Range<Vaddr>) -> u32 {
    let first = range.start >> STRIPE_SHIFT;
    let last = (range.end - 1) >> STRIPE_SHIFT;
    if last - first + 1 >= NR_WORDS {
        return (1u32 << NR_WORDS) - 1;
    }
    let mut mask = 0u32;
    for r in first..=last {
        mask |= 1 << (r % NR_WORDS);
    }
    mask
}

impl VmSpace {
    fn lock_word(&self, idx: usize, exclusive: bool) {
        let w = &self.backend().words()[idx];
        loop {
            let cur = w.load(Ordering::Acquire);
            let free = if exclusive {
                cur & (WRITER | READERS) == 0
            } else {
                cur & (WRITER | WRITER_WAITING) == 0
            };
            if free {
                let new = if exclusive {
                    (cur | WRITER) & !WRITER_WAITING
                } else {
                    cur + 1
                };
                if w.compare_exchange(cur, new, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return;
                }
                LOCK_CAS_RETRIES.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            // Contended: say so in the word, then sleep in the host until it
            // changes. Nothing spins.
            let want = cur | WAITERS | if exclusive { WRITER_WAITING } else { 0 };
            if want != cur
                && w.compare_exchange(cur, want, Ordering::Relaxed, Ordering::Relaxed)
                    .is_err()
            {
                LOCK_CAS_RETRIES.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            LOCK_WAITS.fetch_add(1, Ordering::Relaxed);
            self.backend().wait(idx, want);
        }
    }

    /// One atomic read-modify-write that releases and clears the waiters bit,
    /// returning the old value; a wake-up only if the bit was set.
    fn unlock_word(&self, idx: usize, exclusive: bool) {
        let w = &self.backend().words()[idx];
        let woke = if exclusive {
            w.fetch_and(!(WRITER | WAITERS), Ordering::Release) & WAITERS != 0
        } else {
            let mut old = w.load(Ordering::Relaxed);
            loop {
                let dec = old - 1;
                let new = if dec & READERS == 0 {
                    dec & !WAITERS
                } else {
                    dec
                };
                match w.compare_exchange_weak(old, new, Ordering::Release, Ordering::Relaxed) {
                    Ok(_) => break,
                    Err(cur) => old = cur,
                }
            }
            old & WAITERS != 0 && (old - 1) & READERS == 0
        };
        if woke {
            self.backend().wake(idx);
        }
    }

    fn lock_range(&self, range: &Range<Vaddr>, exclusive: bool) -> u32 {
        let mask = stripe_mask(range);
        for i in 0..NR_WORDS {
            if mask & (1 << i) != 0 {
                self.lock_word(i, exclusive);
            }
        }
        mask
    }

    fn unlock_range(&self, mask: u32, exclusive: bool) {
        for i in (0..NR_WORDS).rev() {
            if mask & (1 << i) != 0 {
                self.unlock_word(i, exclusive);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// VmSpace
// ---------------------------------------------------------------------------

/// A virtual address space for user-mode tasks.
pub struct VmSpace {
    backend: Option<Backend>,
    /// Allocated here, in task context, so that `Drop` allocates nothing.
    retire: Option<Box<retire::Node>>,
}

impl core::fmt::Debug for VmSpace {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VmSpace")
            .field("backend", &self.backend)
            .finish()
    }
}

impl FlushTarget for VmSpace {
    fn flush(&self, op: &TlbFlushOpKind) {
        self.backend().flush(op);
    }
}

impl VmSpace {
    /// Creates an empty space that can be populated before activation.
    pub fn new() -> Self {
        Self {
            backend: Some(Backend::new()),
            retire: Some(Box::new(retire::Node::empty())),
        }
    }

    #[inline(always)]
    fn backend(&self) -> &Backend {
        self.backend.as_ref().unwrap()
    }

    #[inline]
    fn root(&self) -> HostPaddr {
        self.backend().root()
    }

    /// Gets an immutable cursor in the virtual address range. Takes the range
    /// lock shared for its lifetime; may sleep in the host if contended.
    pub fn cursor<'a, G: AsAtomicModeGuard>(
        &'a self,
        _guard: &'a G,
        va: &Range<Vaddr>,
    ) -> Result<Cursor<'a>> {
        check_range(va)?;
        let mask = self.lock_range(va, false);
        Ok(Cursor {
            core: Core {
                space: self,
                va: va.start,
                range: va.clone(),
                mask,
                exclusive: false,
            },
        })
    }

    /// Gets a mutable cursor in the virtual address range. Takes the range
    /// lock exclusively for its lifetime; may sleep in the host if contended.
    pub fn cursor_mut<'a, G: AsAtomicModeGuard>(
        &'a self,
        _guard: &'a G,
        va: &Range<Vaddr>,
    ) -> Result<CursorMut<'a>> {
        check_range(va)?;
        let mask = self.lock_range(va, true);
        Ok(CursorMut {
            core: Core {
                space: self,
                va: va.start,
                range: va.clone(),
                mask,
                exclusive: true,
            },
            flusher: TlbFlusher::new(self, disable_preempt()),
        })
    }

    /// Activates the space on this virtual CPU. The IRQ guard excludes
    /// another activation until the host record and the owner agree.
    pub fn activate(self: &Arc<Self>, guard: &DisabledLocalIrqGuard) {
        if self.backend().is_active() {
            return;
        }
        // Keep the old space alive until vm_activate publishes the new id.
        // The caller's Arc keeps the new one alive across the service.
        self.backend().activate();
        ACTIVE_SPACE_OWNER
            .get_with(guard)
            .set(Some(Arc::clone(self)));
    }

    fn check_active(&self, vaddr: Vaddr, len: usize) -> Result<()> {
        if !self.backend().is_active() || !is_in_user_space(vaddr, len) {
            return Err(Error::AccessDenied);
        }
        Ok(())
    }

    /// Creates a reader for the current task's active user space.
    /// The task must keep this space active while using the reader.
    #[inline]
    pub fn reader(&self, vaddr: Vaddr, len: usize) -> Result<VmReader<'_, Fallible>> {
        self.check_active(vaddr, len)?;
        // SAFETY: The checked range lies in user space.
        Ok(unsafe { VmReader::from_user_space(vaddr as *const u8, len) })
    }

    /// Creates a writer for the current task's active user space.
    /// The task must keep this space active while using the writer.
    #[inline]
    pub fn writer(&self, vaddr: Vaddr, len: usize) -> Result<VmWriter<'_, Fallible>> {
        self.check_active(vaddr, len)?;
        // SAFETY: The checked range lies in user space.
        Ok(unsafe { VmWriter::from_user_space(vaddr as *mut u8, len) })
    }

    /// Creates a reader/writer pair over the same range.
    /// The task must keep this space active while using either handle.
    #[inline]
    pub fn reader_writer(
        &self,
        vaddr: Vaddr,
        len: usize,
    ) -> Result<(VmReader<'_, Fallible>, VmWriter<'_, Fallible>)> {
        self.check_active(vaddr, len)?;
        // SAFETY: Both handles use the same checked user range.
        Ok(unsafe {
            (
                VmReader::from_user_space(vaddr as *const u8, len),
                VmWriter::from_user_space(vaddr as *mut u8, len),
            )
        })
    }
}

impl Default for VmSpace {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for VmSpace {
    /// Must neither sleep nor cross: it may run inside the post-schedule
    /// handler with interrupts off. It only pushes the space onto the retire
    /// list, lock-free and without allocating.
    fn drop(&mut self) {
        if let (Some(backend), Some(mut node)) = (self.backend.take(), self.retire.take()) {
            node.backend = Some(backend);
            retire::push(node);
        }
    }
}

crate::cpu_local! {
    /// Owns the active space. Readers use the vCPU record for its identity.
    static ACTIVE_SPACE_OWNER: Cell<Option<Arc<VmSpace>>> = Cell::new(None);
}

fn check_range(va: &Range<Vaddr>) -> Result<()> {
    if !va.start.is_multiple_of(PAGE_SIZE)
        || !va.end.is_multiple_of(PAGE_SIZE)
        || va.start >= va.end
    {
        return Err(Error::InvalidArgs);
    }
    if !is_in_user_space(va.start, va.end - va.start) {
        return Err(Error::AccessDenied);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// What both cursors share
// ---------------------------------------------------------------------------

struct Core<'a> {
    space: &'a VmSpace,
    va: Vaddr,
    range: Range<Vaddr>,
    mask: u32,
    exclusive: bool,
}

impl Core<'_> {
    fn end_for(&self, len: usize) -> Vaddr {
        assert!(len.is_multiple_of(PAGE_SIZE), "unaligned cursor length");
        assert!(
            len <= self.range.end - self.va,
            "length exceeds cursor range"
        );
        self.va + len
    }

    fn slot(&self, va: Vaddr) -> Option<VmQueriedItem<'_>> {
        debug_assert!(self.range.contains(&va));
        let leaf = page_table::walk(self.space.root(), va)?;
        // SAFETY: The cursor's range lock keeps the leaf's grant frame alive.
        let paddr = unsafe { meta::from_host(leaf.host_paddr) };
        Some(VmQueriedItem::MappedRam {
            // SAFETY: The leaf owns a reference throughout the cursor borrow.
            frame: unsafe { FrameRef::borrow_paddr(paddr) },
            prop: PageProperty::new_user(leaf.flags, CachePolicy::Writeback),
        })
    }

    fn query(&mut self) -> Result<(Range<Vaddr>, Option<VmQueriedItem<'_>>)> {
        let va = self.va;
        if va >= self.range.end {
            return Err(Error::InvalidArgs);
        }
        Ok((va..va + PAGE_SIZE, self.slot(va)))
    }

    fn find_next(&mut self, len: usize) -> Option<Vaddr> {
        let end = self.end_for(len);
        match page_table::next_mapped(self.space.root(), self.va, end) {
            Some(v) => {
                self.va = v;
                Some(v)
            }
            None => {
                self.va = end;
                None
            }
        }
    }

    fn jump(&mut self, va: Vaddr) -> Result<()> {
        assert!(va.is_multiple_of(PAGE_SIZE), "jump to an unaligned address");
        if !self.range.contains(&va) {
            return Err(Error::InvalidArgs);
        }
        self.va = va;
        Ok(())
    }
}

impl Drop for Core<'_> {
    fn drop(&mut self) {
        self.space.unlock_range(self.mask, self.exclusive);
    }
}

// ---------------------------------------------------------------------------
// Cursor
// ---------------------------------------------------------------------------

/// The cursor for querying over the VM space without modifying it. Holds the
/// range lock shared: a relaxation of the tree, whose read cursors lock
/// exclusively too, and a safe one, because a `Cursor` changes nothing.
pub struct Cursor<'a> {
    core: Core<'a>,
}

impl Cursor<'_> {
    pub(crate) fn has_l1_table(&self) -> bool {
        page_table::leaf_table(self.core.space.root(), self.core.va).is_some()
    }

    /// Queries the mapping at the current virtual address.
    pub fn query(&mut self) -> Result<(Range<Vaddr>, Option<VmQueriedItem<'_>>)> {
        self.core.query()
    }

    /// Moves the cursor forward to the next mapped virtual address within
    /// `len` bytes, or past them.
    pub fn find_next(&mut self, len: usize) -> Option<Vaddr> {
        self.core.find_next(len)
    }

    /// Jumps to the virtual address.
    pub fn jump(&mut self, va: Vaddr) -> Result<()> {
        self.core.jump(va)
    }

    /// The virtual address of the current slot.
    pub fn virt_addr(&self) -> Vaddr {
        self.core.va
    }
}

// ---------------------------------------------------------------------------
// CursorMut
// ---------------------------------------------------------------------------

/// The cursor for modifying the mappings in VM space. Holds the range lock
/// exclusively.
pub struct CursorMut<'a> {
    // Dropped in this order: pending flushes are dispatched before the range
    // lock (in `core`) is released.
    flusher: TlbFlusher<'a, DisabledPreemptGuard>,
    core: Core<'a>,
}

impl<'a> CursorMut<'a> {
    /// Queries the mapping at the current virtual address.
    pub fn query(&mut self) -> Result<(Range<Vaddr>, Option<VmQueriedItem<'_>>)> {
        self.core.query()
    }

    /// Moves the cursor forward to the next mapped virtual address.
    pub fn find_next(&mut self, len: usize) -> Option<Vaddr> {
        self.core.find_next(len)
    }

    /// Jumps to the virtual address.
    pub fn jump(&mut self, va: Vaddr) -> Result<()> {
        self.core.jump(va)
    }

    /// The virtual address of the current slot.
    pub fn virt_addr(&self) -> Vaddr {
        self.core.va
    }

    /// The dedicated TLB flusher for this cursor.
    pub fn flusher(&mut self) -> &mut TlbFlusher<'a, DisabledPreemptGuard> {
        &mut self.flusher
    }

    /// Maps a frame in an empty slot and advances one page.
    pub fn map(&mut self, frame: UFrame, prop: PageProperty) {
        let va = self.core.va;
        assert!(self.core.range.contains(&va), "cursor past end of range");
        let mode = if MAP_TEST_SLEEP.load(Ordering::Relaxed) {
            AllocationMode::DelayForTest
        } else {
            AllocationMode::Normal
        };
        page_table::map(self.core.space.backend(), va, frame, prop, mode);
        self.core.va += PAGE_SIZE;
    }

    /// Clears the mappings in the next `len` bytes and returns their count.
    /// Flushes stale translations before releasing the frames.
    pub fn unmap(&mut self, len: usize) -> usize {
        let start = self.core.va;
        let end = self.core.end_for(len);
        let space = self.core.space;

        self.flusher.dispatch_tlb_flush();
        let backend = space.backend();
        let n = unmap_mapped(backend, start..end);
        if start == 0 && end == MAX_USERSPACE_VADDR {
            // Destruction will also reclaim the remaining upper levels.
            backend.mark_cleared();
        } else if n != 0 && !crate::task::preempt::cpu_local::irq_is_off() {
            let first = start.next_multiple_of(L1_REGION_SIZE);
            // The unmappable top page shares the final 2 MiB PMD; treat
            // `MAX_USERSPACE_VADDR` as the end of that PMD so it can be reclaimed.
            let aligned_end = if end == MAX_USERSPACE_VADDR {
                end + PAGE_SIZE
            } else {
                end
            };
            let limit = aligned_end & !(L1_REGION_SIZE - 1);
            if first < limit {
                backend.free_empty_page_tables(first, limit);
            }
        }
        self.core.va = end;
        n
    }

    /// Updates the first mapping in the next `len` bytes and advances past it.
    ///
    /// Returns `None` and moves the cursor to the end of the range if no
    /// mapping is found. Callers flush stale translations as needed.
    pub fn protect_next(
        &mut self,
        len: usize,
        mut op: impl FnMut(&mut PageFlags, &mut CachePolicy),
    ) -> Option<Range<Vaddr>> {
        let end = self.core.end_for(len);
        let mut found = None;
        page_table::for_each_mapped_until(
            self.core.space.root(),
            self.core.va,
            end,
            &mut |va, entry| {
                let old = entry.snapshot().flags;
                let mut flags = old;
                let mut cache = CachePolicy::Writeback;
                op(&mut flags, &mut cache);
                assert_eq!(cache, CachePolicy::Writeback);
                if flags != old {
                    entry.protect(flags);
                }
                found = Some(va..va + PAGE_SIZE);
                false
            },
        );
        self.core.va = found.as_ref().map_or(end, |range| range.end);
        found
    }
}

/// Holds a small batch of frame references through synchronous invalidation.
/// Keeps stack usage bounded and avoids allocating when the grant is full.
#[inline(never)]
fn unmap_mapped(backend: &Backend, range: Range<Vaddr>) -> usize {
    let mut frames = [HostPaddr(0); UNMAP_BATCH_PAGES];
    let mut total = 0;
    let mut count = 0;
    let mut start = 0;
    let mut end = 0;
    let flush_fn = |start, end, frames: &[HostPaddr]| {
        backend.flush(&TlbFlushOpKind::Range(start..end));
        count_unmap(frames.len());
        // SAFETY: Each cleared leaf transferred one UFrame reference.
        // The synchronous flush has invalidated its old translation.
        unsafe { meta::release_mappings(frames) };
    };
    page_table::for_each_mapped_until(backend.root(), range.start, range.end, &mut |va, entry| {
        if count != 0
            && (count == frames.len() || va >> L1_REGION_SHIFT != start >> L1_REGION_SHIFT)
        {
            flush_fn(start, end, &frames[..count]);
            count = 0;
        }
        if count == 0 {
            start = va;
        }
        frames[count] = entry.take().host_paddr;
        end = va + PAGE_SIZE;
        count += 1;
        total += 1;
        true
    });
    if count != 0 {
        flush_fn(start, end, &frames[..count]);
    }
    total
}

fn count_unmap(count: usize) {
    if let Some(stats) = abi::mem_stats() {
        stats.unmaps.fetch_add(1, Ordering::Relaxed);
        stats.unmapped.fetch_add(count as u64, Ordering::Relaxed);
    }
}

/// The result of a query over the VM space.
pub enum VmQueriedItem<'a> {
    /// The slot is mapped to a frame of RAM.
    MappedRam {
        /// The mapped frame, borrowed for the cursor's lifetime.
        frame: FrameRef<'a, dyn AnyUFrameMeta>,
        /// The property of the slot.
        prop: PageProperty,
    },
}

impl VmQueriedItem<'_> {
    /// Returns the page property of the mapped item.
    pub fn prop(&self) -> &PageProperty {
        match self {
            Self::MappedRam { prop, .. } => prop,
        }
    }
}

// ---------------------------------------------------------------------------
// The retire list
// ---------------------------------------------------------------------------

/// Dropped spaces wait here to be destroyed. vOSTD cannot own a task on this
/// host to do it (a task spawned before the kernel proper injects its scheduler
/// installs OSTD's default and the injection panics; one spawned after is not
/// a thread the kernel proper's scheduler will enqueue),
/// so the list is drained at the next point on any virtual CPU that may sleep:
/// the stubs of `vm_create` and `vcpu_idle`, and every sleeping service's stub
/// whose caller holds no guard and has interrupts on.
pub(crate) mod retire {
    use super::*;

    pub(crate) struct Node {
        next: *mut Node,
        pub(super) backend: Option<Backend>,
    }

    // SAFETY: a node is owned by exactly one party at a time: the space, then
    // the list, then the drainer.
    unsafe impl Send for Node {}
    // SAFETY: the raw link is touched only by the party that owns the node.
    unsafe impl Sync for Node {}

    impl Node {
        pub(super) fn empty() -> Self {
            Self {
                next: core::ptr::null_mut(),
                backend: None,
            }
        }
    }

    static HEAD: AtomicPtr<Node> = AtomicPtr::new(core::ptr::null_mut());
    static DRAINING: AtomicBool = AtomicBool::new(false);

    /// Lock-free push; neither sleeps nor crosses.
    pub(super) fn push(node: Box<Node>) {
        let node = Box::into_raw(node);
        let mut head = HEAD.load(Ordering::Relaxed);
        loop {
            // SAFETY: the node is ours until the exchange publishes it.
            unsafe { (*node).next = head };
            match HEAD.compare_exchange_weak(head, node, Ordering::Release, Ordering::Relaxed) {
                Ok(_) => break,
                Err(h) => head = h,
            }
        }
        RETIRED.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether the caller may sleep here: a virtual CPU's task (or bootstrap)
    /// context, no guard, no spin lock, virtual interrupts enabled.
    fn safe() -> bool {
        crate::vcpu::is_up()
            && crate::task::preempt::cpu_local::get_guard_count() == 0
            && !crate::task::preempt::cpu_local::irq_is_off()
            && crate::sync::r2::held() == 0
    }

    /// Drains the list if this is a point where sleeping is allowed, and no
    /// other virtual CPU (nor this one, further up the stack) is draining.
    pub(crate) fn drain_if_safe() {
        if HEAD.load(Ordering::Relaxed).is_null() || !safe() {
            return;
        }
        if DRAINING.swap(true, Ordering::Acquire) {
            return;
        }
        let mut p = HEAD.swap(core::ptr::null_mut(), Ordering::Acquire);
        while !p.is_null() {
            // SAFETY: the swap took the whole list; each node came from
            // `Box::into_raw` in `push`.
            let node = unsafe { Box::from_raw(p) };
            p = node.next;
            destroy(*node);
            DRAINED.fetch_add(1, Ordering::Relaxed);
        }
        DRAINING.store(false, Ordering::Release);
    }

    /// Releases all remaining mappings before teardown.
    fn destroy(mut node: Node) {
        let backend = node.backend.take().unwrap();
        if !backend.was_cleared() {
            unmap_mapped(&backend, 0..MAX_USERSPACE_VADDR);
        }
        backend.destroy();
    }
}
