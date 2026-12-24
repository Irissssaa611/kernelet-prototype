// SPDX-License-Identifier: MPL-2.0

//! Virtual memory space management.
//!
//! A `VmSpace` *is* the tenant process's Linux address space. Its page table
//! is Linux's, written only by the endovisor's `vm_*` services and read here
//! through the direct map; vOSTD keeps no page table of its own.
//!
//! What vOSTD adds on top of the host's page table:
//!
//! - the **range lock** that the tree's cursor gets from its page-table node
//!   locks, and that the kernel proper relies on: 64-bit words striped by
//!   2 MiB region, `CursorMut` exclusive and `Cursor` shared, one
//!   compare-and-swap uncontended and `vm_wait`/`vm_wake` when contended;
//! - the **withheld set** of pages mapped without read permission, which a
//!   Linux page table cannot express and which therefore have no host entry at
//!   all;
//! - frame references held by the entries (`into_raw` after a successful map,
//!   `from_raw` when an unmap reads the entry back), and their release after
//!   the flush and an RCU grace period;
//! - the **retire list** of dropped spaces, drained where sleeping is
//!   allowed, because the last reference can go inside the post-schedule
//!   handler with interrupts off.

use alloc::{boxed::Box, collections::BTreeMap, sync::Arc};
use core::{
    cell::Cell,
    ops::Range,
    sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering},
};

use super::{
    CachePolicy, HasPaddr, HostPaddr, MAX_USERSPACE_VADDR, PAGE_SIZE, PageFlags, PageProperty,
    UFrame, Vaddr,
    backend::Backend,
    frame::{FrameRef, meta, untyped::AnyUFrameMeta},
    io::{Fallible, VmReader, VmWriter},
    is_in_user_space, page_table,
    tlb::{FlushTarget, TlbFlusher},
};
use crate::{
    Error, abi,
    irq::DisabledLocalIrqGuard,
    prelude::Result,
    sync::SpinLock,
    task::{DisabledPreemptGuard, atomic_mode::AsAtomicModeGuard, disable_preempt},
};

// ---------------------------------------------------------------------------
// The test hook and the counters (read through `crate::klet`)
// ---------------------------------------------------------------------------

/// The contended-cursor test: every map carries the endovisor's test-sleep
/// bit, so that a cursor's holder sleeps inside `vm_map` and another virtual
/// CPU's cursor over the same range has to take the range lock's slow path.
pub(crate) static MAP_TEST_SLEEP: AtomicBool = AtomicBool::new(false);

pub(crate) static LOCK_CAS_RETRIES: AtomicU64 = AtomicU64::new(0);
pub(crate) static LOCK_WAITS: AtomicU64 = AtomicU64::new(0);
pub(crate) static RETIRED: AtomicU64 = AtomicU64::new(0);
pub(crate) static DRAINED: AtomicU64 = AtomicU64::new(0);
pub(crate) static WITHHELD_IN: AtomicU64 = AtomicU64::new(0);
pub(crate) static WITHHELD_OUT: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------------------
// The range lock
// ---------------------------------------------------------------------------

const WRITER: u64 = 1 << 63;
const WAITERS: u64 = 1 << 62;
/// New readers defer to a waiting writer, so that a writer cannot starve.
const WRITER_WAITING: u64 = 1 << 61;
const READERS: u64 = WRITER_WAITING - 1;
const STRIPE_SHIFT: usize = 21; // 2 MiB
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

/// A page mapped without read permission: no host entry, the frame's
/// reference held here.
type Withheld = BTreeMap<Vaddr, (UFrame, PageProperty)>;

/// A virtual address space for user-mode tasks.
pub struct VmSpace {
    backend: Option<Backend>,
    withheld: SpinLock<Withheld>,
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
    fn flush(&self, va: Vaddr, len: usize) {
        self.backend().flush(va, len);
    }
}

fn prot_bits(prop: &PageProperty) -> u32 {
    assert!(
        prop.cache == CachePolicy::Writeback,
        "only write-back memory can be mapped for a tenant on this host"
    );
    let mut p = 0;
    if prop.flags.contains(PageFlags::R) {
        p |= abi::KLET_PROT_READ;
    }
    if prop.flags.contains(PageFlags::W) {
        p |= abi::KLET_PROT_WRITE;
    }
    if prop.flags.contains(PageFlags::X) {
        p |= abi::KLET_PROT_EXEC;
    }
    p
}

fn rwx(flags: PageFlags) -> PageFlags {
    flags & PageFlags::RWX
}

impl VmSpace {
    /// Creates a new VM address space: in the native build, `vm_create`, a
    /// Linux address space with its one area, ready for `map` before any
    /// carrier runs in it.
    pub fn new() -> Self {
        Self {
            backend: Some(Backend::new()),
            withheld: SpinLock::new(BTreeMap::new()),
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

    /// Creates a reader to read data from the user space of the current task.
    #[inline]
    pub fn reader(&self, vaddr: Vaddr, len: usize) -> Result<VmReader<'_, Fallible>> {
        self.check_active(vaddr, len)?;
        // SAFETY: The range was checked above. The reader borrows this
        // space, which keeps the root alive even across a context switch.
        Ok(unsafe { VmReader::<Fallible>::from_space(self.root(), vaddr, len) })
    }

    /// Creates a writer to write data into the user space.
    #[inline]
    pub fn writer(&self, vaddr: Vaddr, len: usize) -> Result<VmWriter<'_, Fallible>> {
        self.check_active(vaddr, len)?;
        // SAFETY: The checked range and the borrow of this space cover the writer.
        Ok(unsafe { VmWriter::<Fallible>::from_space(self.root(), vaddr, len) })
    }

    /// Creates a reader/writer pair over the same range.
    #[inline]
    pub fn reader_writer(
        &self,
        vaddr: Vaddr,
        len: usize,
    ) -> Result<(VmReader<'_, Fallible>, VmWriter<'_, Fallible>)> {
        self.check_active(vaddr, len)?;
        // SAFETY: Both handles borrow this space and use the checked range.
        Ok(unsafe {
            (
                VmReader::<Fallible>::from_space(self.root(), vaddr, len),
                VmWriter::<Fallible>::from_space(self.root(), vaddr, len),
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
            node.withheld = core::mem::take(&mut *self.withheld.lock());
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
        let (paddr, prop) = if let Some(leaf) = page_table::walk(self.space.root(), va) {
            // SAFETY: Each tenant leaf holds a grant frame. The cursor's
            // range lock prevents another writer from removing the mapping.
            let paddr = unsafe { meta::from_host(leaf.host_paddr) };
            (
                paddr,
                PageProperty::new_user(leaf.flags, CachePolicy::Writeback),
            )
        } else {
            let set = self.space.withheld.lock();
            let (frame, prop) = set.get(&va)?;
            (frame.paddr(), *prop)
        };
        Some(VmQueriedItem::MappedRam {
            // SAFETY: The entry or the set owns a UFrame reference. The
            // range lock keeps it there while the cursor is borrowed.
            frame: unsafe { FrameRef::borrow_paddr(paddr) },
            prop,
        })
    }

    /// The first mapped slot in `[va, end)`: the table merged with the set.
    fn next_mapped(&self, va: Vaddr, end: Vaddr) -> Option<Vaddr> {
        let t = page_table::next_present(self.space.root(), va, end);
        let w = self
            .space
            .withheld
            .lock()
            .range(va..end)
            .next()
            .map(|(&v, _)| v);
        match (t, w) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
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
        match self.next_mapped(self.va, end) {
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

/// Owns every cloned frame until the host has installed its mapping.
struct CopyBatch {
    maps: [abi::VmPage; abi::VM_BATCH_MAX],
    frames: [Option<UFrame>; abi::VM_BATCH_MAX],
    num_maps: usize,
}

impl CopyBatch {
    fn new() -> Self {
        Self {
            maps: [abi::VmPage::default(); abi::VM_BATCH_MAX],
            frames: [const { None }; abi::VM_BATCH_MAX],
            num_maps: 0,
        }
    }

    fn submit(&mut self, src: &VmSpace, dst: &VmSpace) {
        let mapped = dst
            .backend()
            .copy_batch(src.backend(), &self.maps[..self.num_maps]);
        for frame in &mut self.frames[..mapped] {
            // Transfer exactly the completed prefix even if a later map failed.
            let _ = frame.take().unwrap().into_raw();
        }
        assert_eq!(mapped, self.num_maps, "partial mapping batch");
        self.num_maps = 0;
    }
}

impl<'a> CursorMut<'a> {
    /// Copies present pages into an empty range at the same address in another
    /// space, removing write access in both spaces. Returns the number of pages
    /// copied and advances both cursors. The caller must flush the source before
    /// publishing the child. Ranges with withheld pages need the ordinary cursor
    /// path, so return `None` without changing either cursor in that case.
    pub fn try_copy_cow_from(&mut self, src: &mut CursorMut<'_>, len: usize) -> Option<usize> {
        let start = src.core.va;
        assert_eq!(start, self.core.va);
        assert!(len <= src.core.range.end - start);
        let end = start + len;
        let mut ranges = [(start..end, 0)];
        if !self.try_copy_cow_ranges_from(src, &mut ranges) {
            return None;
        }
        src.core.va = end;
        self.core.va = end;
        Some(ranges[0].1)
    }

    /// Copies sorted, disjoint ranges into empty slots at the same addresses.
    /// Both cursors stay in place. Counts are written per range. The caller
    /// must flush the parent before publishing the child. A withheld source
    /// page returns false before any page or count is changed.
    pub fn try_copy_cow_ranges_from(
        &mut self,
        src: &mut CursorMut<'_>,
        ranges: &mut [(Range<Vaddr>, usize)],
    ) -> bool {
        let parent = src.core.space;
        let child = self.core.space;
        assert!(!core::ptr::eq(parent, child));
        let mut prev = src.core.range.start.max(self.core.range.start);
        let limit = src.core.range.end.min(self.core.range.end);
        for (range, _) in ranges.iter() {
            assert!(prev <= range.start && range.start <= range.end && range.end <= limit);
            assert!(range.start.is_multiple_of(PAGE_SIZE) && range.end.is_multiple_of(PAGE_SIZE));
            prev = range.end;
        }
        {
            let withheld = parent.withheld.lock();
            if !withheld.is_empty()
                && ranges
                    .iter()
                    .any(|(range, _)| withheld.range(range.clone()).next().is_some())
            {
                return false;
            }
        }
        for (range, _) in ranges.iter() {
            assert!(self.core.next_mapped(range.start, range.end).is_none());
        }

        let mut batch = CopyBatch::new();
        for (range, count) in ranges {
            let (start, end) = (range.start, range.end);
            let mut copied = 0;
            page_table::for_each_present_until(parent.root(), start, end, &mut |va, leaf| {
                // SAFETY: the source PTE owns a user frame reference and the
                // exclusive source cursor keeps it live through the clone.
                let paddr = unsafe { meta::from_host(leaf.host_paddr) };
                // SAFETY: The same lock keeps the mapping alive until cloned.
                let frame = unsafe { FrameRef::<dyn AnyUFrameMeta>::borrow_paddr(paddr) };
                batch.maps[batch.num_maps] = abi::VmPage {
                    va: va as u64,
                    page_index: meta::to_host(paddr).1 as u64,
                };
                batch.frames[batch.num_maps] = Some((*frame).clone());
                batch.num_maps += 1;
                copied += 1;
                if batch.num_maps == abi::VM_BATCH_MAX {
                    batch.submit(parent, child);
                }
                true
            });
            *count = copied;
        }
        batch.submit(parent, child);
        true
    }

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

    /// Maps a frame into the current slot and moves to the next one.
    ///
    /// # Panics
    ///
    /// Panics if the slot is already mapped, or if the host cannot map it
    /// (which on the tree is a page-table node it cannot allocate).
    pub fn map(&mut self, frame: UFrame, prop: PageProperty) {
        let va = self.core.va;
        assert!(
            va < self.core.range.end,
            "the cursor is past the end of its range"
        );
        let space = self.core.space;

        assert!(
            self.core.slot(va).is_none(),
            "map over a mapped slot {:#x}",
            va
        );
        if !prop.flags.contains(PageFlags::R) {
            // No host entry: the frame's reference goes to the withheld set.
            space.withheld.lock().insert(va, (frame, prop));
            WITHHELD_IN.fetch_add(1, Ordering::Relaxed);
            self.core.va += PAGE_SIZE;
            return;
        }

        let mut prot = prot_bits(&prop);
        if MAP_TEST_SLEEP.load(Ordering::Relaxed) {
            prot |= abi::KLET_PROT_TEST_SLEEP;
        }

        space.backend().map(va, &frame, prot);
        // Only now does the reference pass to the entry.
        let _ = frame.into_raw();
        self.core.va += PAGE_SIZE;
    }

    /// Reports which successive pages are mapped, starting at the current
    /// address. Includes mappings without host PTEs. Does not advance.
    ///
    /// # Panics
    ///
    /// Panics if the slice covers pages beyond the locked range.
    pub fn query_mapped(&self, mapped: &mut [bool]) {
        let start = self.core.va;
        assert!(mapped.len() <= (self.core.range.end - start) / PAGE_SIZE);
        let end = start + mapped.len() * PAGE_SIZE;
        let space = self.core.space;

        mapped.fill(false);
        page_table::for_each_present_until(space.root(), start, end, &mut |va, _| {
            mapped[(va - start) / PAGE_SIZE] = true;
            true
        });
        for (&va, _) in space.withheld.lock().range(start..end) {
            mapped[(va - start) / PAGE_SIZE] = true;
        }
    }

    /// Tries to install frames in successive empty slots with common permissions.
    ///
    /// Each `None` skips one address. Advances past the entire slice, including
    /// holes. Returns the number installed and takes only those frames, in
    /// order. On a short batch the caller retains the remaining frames.
    /// All successful mappings are visible when this returns.
    ///
    /// # Panics
    ///
    /// Panics if the slice exceeds the locked range or the properties are
    /// unsupported. Callers must only supply frames for empty slots.
    #[must_use]
    pub fn map_batch(&mut self, frames: &mut [Option<UFrame>], prop: PageProperty) -> usize {
        let start = self.core.va;
        assert!(frames.len() <= (self.core.range.end - start) / PAGE_SIZE);
        let end = start + frames.len() * PAGE_SIZE;
        let space = self.core.space;
        let mut installed = 0;

        // Withheld mappings have no host PTE. The test hook also needs
        // the ordinary single-page path.
        if !prop.flags.contains(PageFlags::R) || MAP_TEST_SLEEP.load(Ordering::Relaxed) {
            for frame in frames {
                if let Some(frame) = frame.take() {
                    self.map(frame, prop);
                    installed += 1;
                } else {
                    self.core.va += PAGE_SIZE;
                }
            }
            return installed;
        }

        let prot = prot_bits(&prop);
        let mut entries = [abi::VmPage::default(); abi::VM_BATCH_MAX];
        for chunk in frames.chunks_mut(entries.len()) {
            let mut n = 0;
            for slot in chunk.iter() {
                if let Some(frame) = slot {
                    entries[n] = abi::VmPage {
                        va: self.core.va as u64,
                        page_index: meta::to_host(frame.paddr()).1 as u64,
                    };
                    n += 1;
                }
                self.core.va += PAGE_SIZE;
            }
            if n == 0 {
                continue;
            }
            // The range lock excludes overlapping edits. Do not hold the
            // withheld lock across a sleeping service.
            {
                let withheld = space.withheld.lock();
                assert!(
                    withheld.is_empty()
                        || entries[..n]
                            .iter()
                            .all(|e| !withheld.contains_key(&(e.va as Vaddr)))
                );
            }
            let done = space.backend().map_batch(&entries[..n], prot);
            // A prefix counts populated slots, not virtual pages.
            for frame in chunk.iter_mut().filter_map(Option::take).take(done) {
                let _ = frame.into_raw();
            }
            installed += done;
            if done < n {
                self.core.va = end;
                break;
            }
        }
        installed
    }

    /// Replaces the current mapping and advances by one page.
    ///
    /// The exclusive cursor keeps the old frame pinned until the host
    /// finishes invalidating translations. Lockless readers also need a
    /// grace period before we can drop the old mapping's reference.
    pub fn replace_page(&mut self, frame: UFrame, prop: PageProperty) {
        let va = self.core.va;
        assert!(va < self.core.range.end);
        let space = self.core.space;
        let Some(old) = page_table::walk(space.root(), va).filter(|_| {
            prop.flags.contains(PageFlags::R) && !MAP_TEST_SLEEP.load(Ordering::Relaxed)
        }) else {
            // Withheld entries have no corresponding host PTE.
            assert_eq!(self.unmap(PAGE_SIZE), 1);
            self.jump(va).unwrap();
            self.map(frame, prop);
            return;
        };

        // SAFETY: The exclusive cursor pins the old mapping.
        let old_paddr = unsafe { meta::from_host(old.host_paddr) };
        space
            .backend()
            .replace(va, old.host_paddr, frame.paddr(), prot_bits(&prop));
        let _ = frame.into_raw();
        super::rcu::synchronize();
        // SAFETY: under the exclusive range lock the replaced entry owned
        // one reference to this frame. The TLB and readers are drained.
        drop(unsafe { UFrame::from_raw(old_paddr) });
        self.flusher.dispatch_tlb_flush();
        self.core.va += PAGE_SIZE;
    }

    /// Clears the mappings in the next `len` bytes and returns how many there
    /// were. Flushes before it returns, as the tree's does; the frames are
    /// released after the flush and a grace period.
    pub fn unmap(&mut self, len: usize) -> usize {
        let start = self.core.va;
        let end = self.core.end_for(len);
        let space = self.core.space;

        let mut n = unmap_present(space.backend(), start..end);
        // Take one frame at a time so its destructor runs outside the lock.
        let take_next_fn = || {
            let mut set = space.withheld.lock();
            let (&va, _) = set.range(start..end).next()?;
            set.remove(&va)
        };
        while let Some((frame, _)) = take_next_fn() {
            // A reader may still have seen a leaf before it lost read access.
            // Any grace period in unmap_present already covers such readers.
            if n == 0 {
                super::rcu::synchronize();
            }
            drop(frame);
            WITHHELD_OUT.fetch_add(1, Ordering::Relaxed);
            n += 1;
        }
        // As the tree's unmap ends: anything issued before is dispatched too.
        self.flusher.dispatch_tlb_flush();
        self.core.va = end;
        n
    }

    /// Applies `op` to the next mapped slot in the next `len` bytes, and only
    /// that one, which `fork` relies on. Returns the slot's range, or `None`
    /// if there is none (the cursor then stops at the end). Does not flush.
    pub fn protect_next(
        &mut self,
        len: usize,
        mut op: impl FnMut(&mut PageFlags, &mut CachePolicy),
    ) -> Option<Range<Vaddr>> {
        let end = self.core.end_for(len);
        let Some(va) = self.core.next_mapped(self.core.va, end) else {
            self.core.va = end;
            return None;
        };
        let space = self.core.space;
        let VmQueriedItem::MappedRam { frame, prop: old } = self.core.slot(va).unwrap();
        let mut new = old;
        op(&mut new.flags, &mut new.cache);
        let in_table = old.flags.contains(PageFlags::R);
        let readable = new.flags.contains(PageFlags::R);

        match (in_table, readable) {
            (true, true) => {
                if rwx(new.flags) != rwx(old.flags) {
                    space.backend().protect(va, prot_bits(&new));
                }
            }
            (true, false) => {
                let paddr = frame.paddr();
                space.backend().unmap(va, PAGE_SIZE);
                // SAFETY: Under the exclusive range lock, the removed PTE
                // transfers its one UFrame reference to the withheld set.
                let frame = unsafe { UFrame::from_raw(paddr) };
                space.withheld.lock().insert(va, (frame, new));
                WITHHELD_IN.fetch_add(1, Ordering::Relaxed);
            }
            (false, true) => {
                space.backend().map(va, &frame, prot_bits(&new));
                let (frame, _) = space.withheld.lock().remove(&va).unwrap();
                let _ = frame.into_raw();
                WITHHELD_OUT.fetch_add(1, Ordering::Relaxed);
            }
            (false, false) => {
                space.withheld.lock().get_mut(&va).unwrap().1 = new;
            }
        }
        self.core.va = va + PAGE_SIZE;
        Some(va..va + PAGE_SIZE)
    }
}

/// Removes present leaves while the caller holds the exclusive range lock
/// or owns the entire retired space.
fn unmap_present(backend: &Backend, range: Range<Vaddr>) -> usize {
    // Even a completely full grant must be reclaimable. Bound the scratch
    // space by the number of leaves, independent of holes in the range.
    const BATCH_PAGES: usize = 64;
    let mut frames = [0; BATCH_PAGES];
    let mut total = 0;
    if range == (0..MAX_USERSPACE_VADDR) {
        // SAFETY: The full cursor or retired space excludes all other edits.
        let (removed, complete) = unsafe { backend.collect() };
        if !removed.is_empty() {
            super::rcu::synchronize();
            for &host in removed {
                // SAFETY: Each flushed PTE transferred one live grant reference.
                // Aliases appear once per PTE. Prior readers have finished.
                let paddr = unsafe { meta::from_host(HostPaddr(host)) };
                // SAFETY: The cleared mapping owned this forgotten reference.
                drop(unsafe { UFrame::from_raw(paddr) });
            }
            total = removed.len();
        }
        if complete {
            return total;
        }
    }
    let mut start = range.start;
    while start < range.end {
        let mut count = 0;
        let mut end = start;
        page_table::for_each_present_until(backend.root(), start, range.end, &mut |va, leaf| {
            // SAFETY: The caller excludes concurrent changes to this range.
            // Each leaf still owns its grant frame until the host clears it.
            frames[count] = unsafe { meta::from_host(leaf.host_paddr) };
            count += 1;
            end = va + PAGE_SIZE;
            count < BATCH_PAGES
        });
        if count == 0 {
            break;
        }

        backend.unmap(start, end - start);
        super::rcu::synchronize();
        for &paddr in &frames[..count] {
            // SAFETY: Each cleared leaf transferred one forgotten UFrame
            // reference. The host flushed the TLB and prior readers finished.
            drop(unsafe { UFrame::from_raw(paddr) });
        }
        total += count;
        if count < BATCH_PAGES {
            break;
        }
        start = end;
    }
    total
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
        pub(super) withheld: Withheld,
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
                withheld: BTreeMap::new(),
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

    /// Unmap everything (which flushes), release every frame after a grace
    /// period, the withheld set's included, then `vm_destroy`.
    fn destroy(mut node: Node) {
        let backend = node.backend.take().unwrap();
        if backend.was_cleared() || unmap_present(&backend, 0..MAX_USERSPACE_VADDR) == 0 {
            // No batch waited for readers of the old page table.
            super::super::rcu::synchronize();
        }
        drop(node.withheld);
        backend.destroy();
    }
}
