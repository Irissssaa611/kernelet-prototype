// SPDX-License-Identifier: MPL-2.0

//! Data page transfers between the registered allocator and Linux.
//! The allocator sees only mapped pages. The balloon claims each slot
//! before Linux can remove its mapping and keeps it busy until remapped.

use core::{
    alloc::Layout,
    mem::offset_of,
    sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering},
};

use super::{super::meta, BatchedDelta, GlobalFrameAllocator};
use crate::{
    abi::{self, BootArgs, MemoryRange},
    cpu, cpu_local, irq,
    mm::{PAGE_SIZE, Paddr},
    sync::{LocalIrqDisabled, SpinLock},
};

mod blocks;
use blocks::{Blocks, RangeOrigin};

const MAX_ASSIGN_RANGES: usize = 32;
const MAX_ASSIGN_PAGES: usize = 16384;
const RECLAIM_SLOTS: usize = 2;
const MAX_RECLAIM_RANGES: usize = 512;
const MAX_SLOT_PAGES: usize = 8192;
const MAX_WAVE_PAGES: usize = RECLAIM_SLOTS * MAX_SLOT_PAGES;
const LOW_WATERMARK_DIVISOR: usize = 64;
const LOW_WATERMARK_MAX_PAGES: usize = 1024;
const MIN_FREE_PAGES: usize = 16;
const FREE_BATCH_PAGES: isize = 32;
const REFILL_BACKOFF_ALLOCS: usize = 64;

const SLOT_EMPTY: usize = 0;
const SLOT_BUSY: usize = 1;
// Phase 2 is reserved for host-private KLET_SLOT_SUBMITTED in endovisor/kernelet.h.
const SLOT_DONE: usize = 3;
const SLOT_LAST: usize = 1 << 2;
const SLOT_FAILED: usize = 1 << 3;
const REQ_ACTIVE: usize = 1;
const REQ_COUNT_SHIFT: usize = 1;

cpu_local! {
    static FREE_DELTA: BatchedDelta = BatchedDelta::new();
}

#[derive(Clone, Copy)]
enum BlockOrder {
    SmallestFirst,
    LargestFirst,
}

#[derive(Clone, Copy)]
enum PageContents {
    Uninitialized,
    Zeroed,
}

struct PreparedSlot {
    nr_ranges: usize,
    pages: usize,
    hit_conflict: bool,
}

#[repr(C)]
struct SharedRange {
    start: AtomicUsize,
    nr_pages: AtomicUsize,
}

impl SharedRange {
    fn load(&self) -> MemoryRange {
        MemoryRange {
            start: self.start.load(Ordering::Relaxed),
            nr_pages: self.nr_pages.load(Ordering::Relaxed),
        }
    }

    fn store(&self, range: MemoryRange) {
        self.start.store(range.start, Ordering::Relaxed);
        self.nr_pages.store(range.nr_pages, Ordering::Relaxed);
    }
}

#[repr(C, align(64))]
struct SharedSlot {
    state: AtomicUsize,
    nr_ranges: AtomicUsize,
    _pad: [u8; 64 - 2 * size_of::<AtomicUsize>()],
    ranges: [SharedRange; MAX_RECLAIM_RANGES],
}

const _: () = {
    assert!(offset_of!(SharedSlot, state) == 0);
    assert!(offset_of!(SharedSlot, nr_ranges) == 8);
    assert!(offset_of!(SharedSlot, ranges) == 64);
    assert!(size_of::<SharedSlot>() == 64 + MAX_RECLAIM_RANGES * size_of::<MemoryRange>());
};

// Only vOSTD writes ranges. Linux copies them during mem_reclaim and
// publishes Done after the kernel flush and bulk page release.
// Cache-line separate free_pages from host-read/written fields.
#[repr(C, align(64))]
struct Shared {
    free_pages: AtomicIsize,
    _pad0: [u8; 64 - size_of::<AtomicIsize>()],
    low: AtomicUsize,
    // Bit 0 is active; upper bits hold the requested page budget for a wave.
    req: AtomicUsize,
    _pad1: [u8; 64 - 2 * size_of::<AtomicUsize>()],
    slots: [SharedSlot; RECLAIM_SLOTS],
}

const _: () = {
    assert!(offset_of!(Shared, free_pages) == 0);
    assert!(offset_of!(Shared, low) == 64);
    assert!(offset_of!(Shared, req) == 72);
    assert!(offset_of!(Shared, slots) == 128);
    assert!(size_of::<Shared>() == 128 + RECLAIM_SLOTS * size_of::<SharedSlot>());
};

impl Shared {
    // A concurrent allocation may have spent part of the original budget.
    fn try_charge_reclaim(&self, pages: usize, low: usize) -> bool {
        let pages = pages as isize;
        let low = low as isize;
        self.free_pages
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |free| {
                let left = free.checked_sub(pages)?;
                (left >= low).then_some(left)
            })
            .is_ok()
    }

    // The available-block lock serializes collection and slot acquisition.
    fn collect(&self, available: &mut Blocks) {
        for slot in &self.slots {
            if slot.state.load(Ordering::Acquire) != SLOT_DONE {
                continue;
            }
            let nr = slot.nr_ranges.load(Ordering::Relaxed);
            for range in &slot.ranges[..nr] {
                available.insert(range.load(), RangeOrigin::Reclaimed);
            }
            slot.state.store(SLOT_EMPTY, Ordering::Release);
        }
    }

    fn has_done_slot(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| slot.state.load(Ordering::Acquire) == SLOT_DONE)
    }

    fn take_request(&self) -> Option<usize> {
        let req = self.req.swap(0, Ordering::AcqRel);
        if req & REQ_ACTIVE == 0 {
            return None;
        }
        Some((req >> REQ_COUNT_SHIFT).min(MAX_WAVE_PAGES))
    }

    // Acquire an empty slot under the available-block lock.
    fn take_empty_slot(&self, available: &mut Blocks) -> Option<usize> {
        self.collect(available);
        for (idx, slot) in self.slots.iter().enumerate() {
            if slot.state.load(Ordering::Acquire) == SLOT_EMPTY {
                slot.state.store(SLOT_BUSY, Ordering::Release);
                return Some(idx);
            }
        }
        None
    }

    fn has_another_reusable_slot(&self, current: usize) -> bool {
        for (idx, slot) in self.slots.iter().enumerate() {
            if idx == current {
                continue;
            }
            let state = slot.state.load(Ordering::Acquire);
            if state == SLOT_EMPTY || state == SLOT_DONE {
                return true;
            }
        }
        false
    }
}

struct Balloon {
    shared: &'static Shared,
    available: SpinLock<Blocks, LocalIrqDisabled>,
    // Serializes flushing FREE_DELTA into shared.free_pages across CPUs.
    flush_lock: SpinLock<(), LocalIrqDisabled>,
    has_unbacked: AtomicBool,
    refill_backoff: AtomicUsize,
    is_refilling_to_watermark: AtomicBool,
    low: usize,
}

static BALLOON: spin::Once<Balloon> = spin::Once::new();

fn get() -> &'static Balloon {
    BALLOON.get().expect("balloon not initialized")
}

/// Returns the balloon wrapper used internally by vOSTD's frame APIs.
pub(in crate::mm::frame) fn allocator() -> &'static dyn GlobalFrameAllocator {
    get()
}

/// Initializes the balloon allocator with the initial backed and unbacked grant ranges.
///
/// # Safety
///
/// Call once at boot with exclusive access to the data pages, excluding the metadata array.
/// All three addresses must be page aligned and satisfy `first < backed_end <= end`.
/// Pages in `[first, backed_end)` must be mapped, zero-filled, and have slots marked
/// `REF_COUNT_UNUSED_ZEROED` (with `in_list == 0` and `page` initialized).
/// Pages in `[backed_end, end)` must be unmapped with busy slots.
/// `args.balloon_shared` must point to a zeroed, properly aligned `Shared`
/// that stays mapped until all carriers stop.
pub(in crate::mm::frame) unsafe fn init(
    args: &BootArgs,
    first: Paddr,
    backed_end: Paddr,
    end: Paddr,
) {
    // SAFETY: The endovisor embeds the zeroed record in the live instance.
    let shared = unsafe { &*(args.balloon_shared as *const Shared) };
    let mut available = Blocks::default();
    if backed_end < end {
        available.insert(
            MemoryRange {
                start: backed_end,
                nr_pages: (end - backed_end) / PAGE_SIZE,
            },
            RangeOrigin::Startup,
        );
    }
    let balloon = BALLOON.call_once(|| Balloon {
        shared,
        available: SpinLock::new(available),
        flush_lock: SpinLock::new(()),
        has_unbacked: AtomicBool::new(backed_end < end),
        refill_backoff: AtomicUsize::new(0),
        is_refilling_to_watermark: AtomicBool::new(false),
        // Cap the reserve at 4 MiB. A refill targets twice this level.
        low: (super::total_frames() / LOW_WATERMARK_DIVISOR)
            .clamp(MIN_FREE_PAGES, LOW_WATERMARK_MAX_PAGES),
    });
    let initial_pages = (backed_end - first) / PAGE_SIZE;
    super::registered_allocator().add_free_memory(first, backed_end - first);
    shared
        .free_pages
        .store(initial_pages as isize, Ordering::Relaxed);
    // Publish eligibility last. Until now the shrinker ignores this sandbox.
    shared.low.store(balloon.low, Ordering::Release);
}

impl GlobalFrameAllocator for Balloon {
    fn alloc(&self, layout: Layout) -> Option<Paddr> {
        let pages = layout.size() / PAGE_SIZE;
        if pages == 0 || !layout.size().is_multiple_of(PAGE_SIZE) || pages > super::total_frames() {
            return None;
        }
        let allocator = self.buddy();
        // Reserve from free_pages before removing pages from the buddy pools
        // so concurrent reclaim cannot underestimate allocations in flight.
        self.sub_free(pages);
        let addr = allocator.alloc(layout).or_else(|| {
            self.add_free(pages);
            // An order-k request needs an aligned run, even when more
            // than that many isolated pages are already free.
            let order_pages = pages.next_power_of_two().max(layout.align() / PAGE_SIZE);
            if order_pages > super::total_frames() {
                return None;
            }
            loop {
                let progressed = self.deflate_for_alloc(order_pages);
                self.sub_free(pages);
                if let Some(addr) = allocator.alloc(layout) {
                    break Some(addr);
                }
                self.add_free(pages);
                if !progressed {
                    // Synchronize the high-water mark before reporting OOM.
                    super::record_peak_usage();
                    break None;
                }
            }
        })?;
        super::report_allocated(pages);
        self.maybe_refill_watermark();
        Some(addr)
    }

    fn dealloc(&self, addr: Paddr, size: usize) {
        let pages = size / PAGE_SIZE;
        super::report_deallocated(pages);
        self.buddy().dealloc(addr, size);
        // Publish free pages only after the buddy pools hold them.
        self.add_free(pages);
    }

    fn add_free_memory(&self, addr: Paddr, size: usize) {
        let pages = size / PAGE_SIZE;
        self.buddy().add_free_memory(addr, size);
        self.shared
            .free_pages
            .fetch_add(pages as isize, Ordering::Relaxed);
    }
}

impl Balloon {
    fn buddy(&self) -> &'static dyn GlobalFrameAllocator {
        super::registered_allocator()
    }

    fn sub_free(&self, pages: usize) {
        let _ = super::add_batched_delta(
            &self.shared.free_pages,
            &FREE_DELTA,
            -(pages as isize),
            FREE_BATCH_PAGES,
            Some(&self.flush_lock),
        );
    }

    fn add_free(&self, pages: usize) {
        let _ = super::add_batched_delta(
            &self.shared.free_pages,
            &FREE_DELTA,
            pages as isize,
            FREE_BATCH_PAGES,
            Some(&self.flush_lock),
        );
    }

    fn flush_all_free(&self) -> isize {
        let _guard = self.flush_lock.lock();
        let mut total_delta: isize = 0;
        for cpu in cpu::all_cpus() {
            total_delta =
                total_delta.wrapping_add(FREE_DELTA.get_on_cpu(cpu).0.swap(0, Ordering::Relaxed));
        }
        if total_delta != 0 {
            self.shared
                .free_pages
                .fetch_add(total_delta, Ordering::Relaxed)
                + total_delta
        } else {
            self.shared.free_pages.load(Ordering::Relaxed)
        }
    }

    fn sync_has_unbacked(&self, available: &Blocks) {
        self.has_unbacked
            .store(!available.is_empty(), Ordering::Relaxed);
    }

    fn has_reusable_unbacked(&self) -> bool {
        self.has_unbacked.load(Ordering::Relaxed) || self.shared.has_done_slot()
    }

    fn maybe_refill_watermark(&self) {
        let guard = irq::disable_local();
        let delta = &FREE_DELTA.get_with(&guard).0;
        let local = delta.load(Ordering::Relaxed);
        let approx = self.shared.free_pages.load(Ordering::Relaxed) + local;
        if approx >= self.low as isize {
            return;
        }
        drop(guard);
        if !self.has_reusable_unbacked() {
            return;
        }
        let backoff = self.refill_backoff.load(Ordering::Relaxed);
        if backoff > 0 {
            let _ = self.refill_backoff.compare_exchange(
                backoff,
                backoff - 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            );
            return;
        }
        if self.is_refilling_to_watermark.swap(true, Ordering::Acquire) {
            return;
        }
        let exact = self.flush_all_free();
        if exact < self.low as isize {
            let mapped = self.deflate((self.low * 2).saturating_sub(exact.max(0) as usize));
            if mapped > 0 {
                self.refill_backoff.store(0, Ordering::Relaxed);
            } else if self.has_reusable_unbacked() {
                self.refill_backoff
                    .store(REFILL_BACKOFF_ALLOCS, Ordering::Relaxed);
            }
        }
        self.is_refilling_to_watermark
            .store(false, Ordering::Release);
    }

    fn deflate_for_alloc(&self, order_pages: usize) -> bool {
        // Reserve the whole run before dropping the lock, even if mapping it
        // takes several calls. Other vCPUs can still take unrelated ranges.
        let run = {
            let mut available = self.available.lock();
            self.shared.collect(&mut available);
            let run = available.take_aligned_run(order_pages);
            self.sync_has_unbacked(&available);
            run
        };
        let Some((range, origin)) = run else {
            // Pull the largest unbacked ranges first so they can satisfy or
            // coalesce toward the request rather than consuming 1-page holes.
            // Return false so alloc() retries once without draining `available`.
            if self.deflate_with(order_pages, BlockOrder::LargestFirst) > 0 {
                self.refill_backoff.store(0, Ordering::Relaxed);
            }
            return false;
        };

        // Map from high to low so a partial assignment leaves one unmapped prefix.
        let mut remaining = order_pages;
        while remaining > 0 {
            let nr_pages = remaining.min(MAX_ASSIGN_PAGES);
            let start = range.start + (remaining - nr_pages) * PAGE_SIZE;
            let mapped = Self::assign_batch(&[MemoryRange { start, nr_pages }], nr_pages);
            remaining -= mapped;
            if mapped < nr_pages {
                break;
            }
        }
        let mapped = order_pages - remaining;
        if mapped > 0 {
            self.refill_backoff.store(0, Ordering::Relaxed);
        }
        self.finish_assignment(range, origin, mapped);
        mapped == order_pages
    }

    fn deflate(&self, want: usize) -> usize {
        self.deflate_with(want, BlockOrder::SmallestFirst)
    }

    fn collect_assign_batch(
        &self,
        limit: usize,
        order: BlockOrder,
        ranges: &mut [MemoryRange; MAX_ASSIGN_RANGES],
        origins: &mut [RangeOrigin; MAX_ASSIGN_RANGES],
    ) -> (usize, usize) {
        let mut nr = 0;
        let mut requested = 0;
        let mut available = self.available.lock();
        self.shared.collect(&mut available);
        while requested < limit && nr < MAX_ASSIGN_RANGES {
            let take = match order {
                BlockOrder::SmallestFirst => available.take(limit - requested),
                BlockOrder::LargestFirst => available.take_largest(limit - requested),
            };
            let Some((range, origin)) = take else {
                break;
            };
            ranges[nr] = range;
            origins[nr] = origin;
            requested += range.nr_pages;
            nr += 1;
        }
        self.sync_has_unbacked(&available);
        (nr, requested)
    }

    fn deflate_with(&self, mut want: usize, order: BlockOrder) -> usize {
        let mut total_mapped = 0;
        while want > 0 {
            let mut ranges = [MemoryRange::default(); MAX_ASSIGN_RANGES];
            let mut origins = [RangeOrigin::Startup; MAX_ASSIGN_RANGES];
            let (nr, requested) = self.collect_assign_batch(
                want.min(MAX_ASSIGN_PAGES),
                order,
                &mut ranges,
                &mut origins,
            );
            if nr == 0 {
                break;
            }

            let assigned = Self::assign_batch(&ranges[..nr], requested);
            total_mapped += assigned;
            let mut mapped = assigned;
            for (&range, &origin) in ranges[..nr].iter().zip(&origins[..nr]) {
                let n = mapped.min(range.nr_pages);
                self.finish_assignment(range, origin, n);
                mapped -= n;
            }
            if assigned < requested {
                break;
            }
            want -= requested;
        }
        total_mapped
    }

    fn assign_batch(ranges: &[MemoryRange], requested: usize) -> usize {
        // SAFETY: The call borrows a bounded array of disjoint ranges.
        // All slots remain exclusively owned through the synchronous call.
        let result = unsafe { (abi::svc().mem_assign)(ranges.as_ptr(), ranges.len()) };
        let mapped = result.max(0) as usize;
        assert!(mapped <= requested);
        mapped
    }

    fn finish_assignment(&self, mut range: MemoryRange, origin: RangeOrigin, mapped: usize) {
        // Linux fills each range from the high end.
        range.nr_pages -= mapped;
        if mapped > 0 {
            let start = range.start + range.nr_pages * PAGE_SIZE;
            self.return_backed(start, mapped, origin, PageContents::Zeroed);
        }
        if range.nr_pages > 0 {
            let mut available = self.available.lock();
            available.insert(range, origin);
            self.sync_has_unbacked(&available);
        }
    }

    fn release_slots(start: Paddr, pages: usize, contents: PageContents) {
        for i in 0..pages {
            let slot = meta::get_slot(start + i * PAGE_SIZE).unwrap();
            // SAFETY: The balloon owns the busy slot exclusively. When
            // contents is Zeroed, Linux mapped a freshly `__GFP_ZERO` page.
            unsafe {
                match contents {
                    PageContents::Zeroed => slot.mark_unused_zeroed(),
                    PageContents::Uninitialized => slot.mark_unused(),
                }
            }
        }
    }

    fn return_backed(
        &self,
        start: Paddr,
        pages: usize,
        origin: RangeOrigin,
        contents: PageContents,
    ) {
        Self::release_slots(start, pages, contents);
        let size = pages * PAGE_SIZE;
        match origin {
            RangeOrigin::Startup => self.buddy().add_free_memory(start, size),
            RangeOrigin::Reclaimed => self.buddy().dealloc(start, size),
        }
        self.shared
            .free_pages
            .fetch_add(pages as isize, Ordering::Relaxed);
    }

    // Candidates stay in the free count until we commit to reclaiming them.
    fn return_candidate(&self, start: Paddr, pages: usize) {
        Self::release_slots(start, pages, PageContents::Uninitialized);
        self.buddy().dealloc(start, pages * PAGE_SIZE);
    }

    fn abort_slot(&self, slot_idx: usize) {
        let is_abortable = |state: usize| {
            state == SLOT_FAILED || state == SLOT_BUSY || state == (SLOT_BUSY | SLOT_LAST)
        };
        let slot = &self.shared.slots[slot_idx];
        let state = slot.state.load(Ordering::Acquire);
        if !is_abortable(state) {
            return;
        }
        let nr = slot.nr_ranges.load(Ordering::Relaxed);
        for range in &slot.ranges[..nr] {
            let range = range.load();
            self.return_backed(
                range.start,
                range.nr_pages,
                RangeOrigin::Reclaimed,
                PageContents::Uninitialized,
            );
        }
        slot.nr_ranges.store(0, Ordering::Relaxed);
        // Only reset a host-rejected or unaccepted busy slot; never clobber a
        // live SLOT_SUBMITTED or SLOT_DONE slot.
        let _ = slot
            .state
            .try_update(Ordering::Release, Ordering::Acquire, |current| {
                is_abortable(current).then_some(SLOT_EMPTY)
            });
    }

    // Probe downward from max_try, updating max_try to avoid repeated failed locks
    // on larger orders when memory is fragmented.
    fn take_free(&self, limit: usize, max_try: &mut usize) -> Option<MemoryRange> {
        let mut pages = (1 << limit.ilog2()).min(*max_try);
        while pages > 0 {
            let layout = Layout::from_size_align(pages * PAGE_SIZE, PAGE_SIZE).unwrap();
            if let Some(start) = self.buddy().alloc(layout) {
                *max_try = pages;
                return Some(MemoryRange {
                    start,
                    nr_pages: pages,
                });
            }
            pages /= 2;
        }
        *max_try = 0;
        None
    }

    // A frame can also be claimed directly by address. If any slot is
    // already owned, return only the runs we claimed on either side of it.
    fn claim_range(&self, range: MemoryRange) -> bool {
        let mut first = 0;
        for i in 0..range.nr_pages {
            let addr = range.start.checked_add(i * PAGE_SIZE);
            if addr.is_some_and(|addr| meta::MetaSlot::claim_with_zeroed(addr).is_ok()) {
                continue;
            }
            // The other owner keeps this page. Only it leaves the free count.
            self.shared.free_pages.fetch_sub(1, Ordering::Relaxed);
            if first < i {
                self.return_candidate(range.start + first * PAGE_SIZE, i - first);
            }
            first = i + 1;
        }
        if first == 0 {
            return true;
        }
        if first < range.nr_pages {
            self.return_candidate(range.start + first * PAGE_SIZE, range.nr_pages - first);
        }
        false
    }
    fn prepare_reclaim_slot(
        &self,
        slot: &SharedSlot,
        budget: usize,
        max_try: &mut usize,
    ) -> PreparedSlot {
        let free = self.flush_all_free();
        let mut slot_limit = budget
            .min(MAX_SLOT_PAGES)
            .min((free - self.low as isize).max(0) as usize);
        let mut nr = 0usize;
        let mut pages = 0usize;
        let mut hit_conflict = false;

        while slot_limit > 0 && nr < MAX_RECLAIM_RANGES {
            let Some(range) = self.take_free(slot_limit, max_try) else {
                break;
            };
            if !self.claim_range(range) {
                hit_conflict = true;
                break;
            }
            slot.ranges[nr].store(range);
            nr += 1;
            pages += range.nr_pages;
            slot_limit -= range.nr_pages;
        }

        // Charge the whole slot batch once instead of flushing all CPUs per range.
        if pages > 0 {
            self.flush_all_free();
            while nr > 0 && !self.shared.try_charge_reclaim(pages, self.low) {
                nr -= 1;
                let popped = slot.ranges[nr].load();
                pages -= popped.nr_pages;
                self.return_candidate(popped.start, popped.nr_pages);
            }
        }

        let nr_ranges = sort_and_coalesce(&slot.ranges, nr);
        PreparedSlot {
            nr_ranges,
            pages,
            hit_conflict,
        }
    }
}

// In-place Shell sort + adjacent coalescing on the shared slot array.
// Avoids allocating a large array on the IRQ stack while guaranteeing
// strictly ascending non-overlapping ranges for O(N) host validation.
fn sort_and_coalesce(ranges: &[SharedRange], nr: usize) -> usize {
    if nr <= 1 {
        return nr;
    }
    let mut gap = nr / 2;
    while gap > 0 {
        for i in gap..nr {
            let cur = ranges[i].load();
            let mut j = i;
            while j >= gap {
                let prev = ranges[j - gap].load();
                if prev.start <= cur.start {
                    break;
                }
                ranges[j].store(prev);
                j -= gap;
            }
            ranges[j].store(cur);
        }
        gap /= 2;
    }

    let mut out = 0;
    let mut cur = ranges[0].load();
    for item in &ranges[1..nr] {
        let next = item.load();
        if cur.start + cur.nr_pages * PAGE_SIZE == next.start {
            cur.nr_pages += next.nr_pages;
        } else {
            ranges[out].store(cur);
            out += 1;
            cur = next;
        }
    }
    ranges[out].store(cur);
    out + 1
}

// Runs on whichever carrier receives the balloon interrupt. Pipelines up to
// RECLAIM_SLOTS batches per wave so host unmap/free overlaps with guest collection.
pub(crate) fn inflate() {
    let balloon = get();
    let shared = balloon.shared;
    let Some(mut budget) = shared.take_request() else {
        return;
    };

    let mut max_try = MAX_SLOT_PAGES;
    let mut slots_submitted = 0usize;

    loop {
        let slot_idx = {
            let mut available = balloon.available.lock();
            let slot_idx = shared.take_empty_slot(&mut available);
            balloon.sync_has_unbacked(&available);
            slot_idx
        };
        let Some(slot_idx) = slot_idx else {
            // Both slots are already in flight on the host worker.
            break;
        };
        let slot = &shared.slots[slot_idx];
        let prepared = balloon.prepare_reclaim_slot(slot, budget, &mut max_try);
        budget = budget.saturating_sub(prepared.pages);
        slots_submitted += 1;

        let more_possible = budget > 0
            && prepared.pages > 0
            && !prepared.hit_conflict
            && max_try > 0
            && slots_submitted < RECLAIM_SLOTS
            && shared.has_another_reusable_slot(slot_idx);
        let is_last = !more_possible;

        slot.nr_ranges.store(prepared.nr_ranges, Ordering::Release);
        if is_last {
            slot.state.store(SLOT_BUSY | SLOT_LAST, Ordering::Release);
        }

        // SAFETY: The selected slots are busy and absent from both lists.
        // An empty call closes the wave without queuing work.
        if unsafe { (abi::svc().mem_reclaim)() } != 0 {
            balloon.abort_slot(slot_idx);
            break;
        }
        if is_last {
            break;
        }
    }
}
