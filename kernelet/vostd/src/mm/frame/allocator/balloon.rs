// SPDX-License-Identifier: MPL-2.0

//! Data page transfers between the registered allocator and Linux.
//! The allocator sees only mapped pages. The balloon claims each slot
//! before Linux can remove its mapping and keeps it busy until remapped.

use core::{
    alloc::Layout,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use super::{super::meta, GlobalFrameAllocator};
use crate::{
    abi::{self, BootArgs, MemoryRange},
    mm::{PAGE_SIZE, Paddr},
    sync::{LocalIrqDisabled, SpinLock},
};

mod blocks;
use blocks::{Blocks, RangeOrigin};

const MAX_RANGES: usize = 16;
const MAX_PAGES: usize = 512;
const LOW_WATERMARK_DIVISOR: usize = 64;
const MIN_FREE_PAGES: usize = 16;
const PHASE: usize = 3;
const BUSY: usize = 1;
const DONE: usize = 2;
const COUNT_SHIFT: usize = 2;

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

// Only vOSTD writes ranges. Linux copies them during mem_reclaim and
// publishes Done after the kernel flush and release of the last page.
#[repr(C)]
struct Shared {
    free_pages: AtomicUsize,
    low: AtomicUsize,
    // Bits 0 and 1 encode Empty (0), Busy (1) or Done (2). Higher bits
    // hold the next requested page count. Collecting Done preserves it.
    state: AtomicUsize,
    nr_ranges: AtomicUsize,
    ranges: [SharedRange; MAX_RANGES],
}

const _: () = assert!(size_of::<Shared>() == 32 + MAX_RANGES * size_of::<MemoryRange>());

impl Shared {
    // A concurrent allocation may have spent part of the original budget.
    fn try_charge_reclaim(&self, pages: usize, low: usize) -> bool {
        self.free_pages
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |free| {
                free.checked_sub(pages).filter(|&left| left >= low)
            })
            .is_ok()
    }

    // The available-block lock serializes collection and request pickup.
    fn collect(&self, available: &mut Blocks) {
        if self.state.load(Ordering::Acquire) & PHASE != DONE {
            return;
        }
        let nr = self.nr_ranges.load(Ordering::Relaxed);
        for range in &self.ranges[..nr] {
            available.insert(range.load(), RangeOrigin::Reclaimed);
        }
        // A second host scan can post a count while the phase is Done.
        self.state.fetch_and(!PHASE, Ordering::Release);
    }

    fn take_request(&self) -> Option<usize> {
        let state = self.state.load(Ordering::Acquire);
        if state == 0 || state & PHASE != 0 {
            return None;
        }
        self.state
            .compare_exchange(state, BUSY, Ordering::AcqRel, Ordering::Relaxed)
            .ok()?;
        Some((state >> COUNT_SHIFT).min(MAX_PAGES))
    }

    // No worker owns the ranges if submission failed or was skipped.
    fn abort_request(&self, balloon: &Balloon) {
        let nr = self.nr_ranges.load(Ordering::Relaxed);
        for range in &self.ranges[..nr] {
            let range = range.load();
            balloon.return_backed(range.start, range.nr_pages, RangeOrigin::Reclaimed);
        }
        self.state.store(0, Ordering::Release);
    }
}

struct Balloon {
    buddy: spin::Once<&'static dyn GlobalFrameAllocator>,
    shared: &'static Shared,
    available: SpinLock<Blocks, LocalIrqDisabled>,
    is_refilling_to_watermark: AtomicBool,
    low: usize,
}

static BALLOON: spin::Once<Balloon> = spin::Once::new();

fn get() -> &'static Balloon {
    BALLOON.get().expect("balloon not initialized")
}

/// Binds the buddy pools when the registered allocator receives its first pages.
pub fn register_buddy(buddy: &'static dyn GlobalFrameAllocator) {
    get().buddy.call_once(|| buddy);
}

/// Returns the allocator shared by direct callers and `FrameAllocOptions`.
pub fn balloon_allocator() -> &'static dyn GlobalFrameAllocator {
    get()
}

/// # Safety
///
/// Call once at boot with exclusive access to the data pages, excluding the metadata array.
/// All three addresses must be page aligned and satisfy `first < backed_end <= end`.
/// Pages in `[first, backed_end)` must be mapped with unused slots.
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
        buddy: spin::Once::new(),
        shared,
        available: SpinLock::new(available),
        is_refilling_to_watermark: AtomicBool::new(false),
        // Cap the reserve at one batch. A refill targets twice this level.
        low: (super::total_frames() / LOW_WATERMARK_DIVISOR).clamp(MIN_FREE_PAGES, MAX_PAGES),
    });
    super::get_global_frame_allocator().add_free_memory(first, backed_end - first);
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
        let addr = allocator.alloc(layout).or_else(|| {
            // An order-k request needs an aligned run, even when more
            // than that many isolated pages are already free.
            let order_pages = pages.next_power_of_two().max(layout.align() / PAGE_SIZE);
            if order_pages > super::total_frames() {
                return None;
            }
            loop {
                let supplied_run = self.deflate_for_alloc(order_pages);
                let addr = allocator.alloc(layout);
                // Another vCPU can take the new run before this retry.
                // Only grow again if the last transfer supplied a full run.
                if addr.is_some() || !supplied_run {
                    break addr;
                }
            }
        })?;
        let free = self.shared.free_pages.fetch_sub(pages, Ordering::Relaxed) - pages;
        super::report_allocated(pages);
        if free < self.low && !self.is_refilling_to_watermark.swap(true, Ordering::Acquire) {
            let free = self.shared.free_pages.load(Ordering::Relaxed);
            if free < self.low {
                self.deflate(self.low * 2 - free);
            }
            self.is_refilling_to_watermark
                .store(false, Ordering::Release);
        }
        Some(addr)
    }

    fn dealloc(&self, addr: Paddr, size: usize) {
        super::report_deallocated(size / PAGE_SIZE);
        self.shared
            .free_pages
            .fetch_add(size / PAGE_SIZE, Ordering::Relaxed);
        self.buddy().dealloc(addr, size);
    }

    fn add_free_memory(&self, addr: Paddr, size: usize) {
        self.shared
            .free_pages
            .fetch_add(size / PAGE_SIZE, Ordering::Relaxed);
        self.buddy().add_free_memory(addr, size);
    }
}

impl Balloon {
    fn buddy(&self) -> &'static dyn GlobalFrameAllocator {
        *self.buddy.get().expect("missing buddy allocator")
    }

    fn deflate_for_alloc(&self, order_pages: usize) -> bool {
        // Reserve the whole run before dropping the lock, even if mapping it
        // takes several calls. Other vCPUs can still take unrelated ranges.
        let run = {
            let mut available = self.available.lock();
            self.shared.collect(&mut available);
            available.take_aligned_run(order_pages)
        };
        let Some((range, origin)) = run else {
            // Smaller ranges may join pages already free in the buddy pools.
            self.deflate(order_pages);
            return false;
        };

        // Map from high to low so a partial assignment leaves one unmapped prefix.
        let mut remaining = order_pages;
        while remaining > 0 {
            let nr_pages = remaining.min(MAX_PAGES);
            let start = range.start + (remaining - nr_pages) * PAGE_SIZE;
            let mapped = Self::assign_batch(&[MemoryRange { start, nr_pages }], nr_pages);
            remaining -= mapped;
            if mapped < nr_pages {
                break;
            }
        }
        self.finish_assignment(range, origin, order_pages - remaining);
        remaining == 0
    }

    fn deflate(&self, mut want: usize) {
        while want > 0 {
            let mut ranges = [MemoryRange::default(); MAX_RANGES];
            let mut origins = [RangeOrigin::Startup; MAX_RANGES];
            let mut nr = 0;
            let mut requested = 0;
            {
                let mut available = self.available.lock();
                self.shared.collect(&mut available);
                let limit = want.min(MAX_PAGES);
                while requested < limit && nr < MAX_RANGES {
                    let Some((range, origin)) = available.take(limit - requested) else {
                        break;
                    };
                    ranges[nr] = range;
                    origins[nr] = origin;
                    requested += range.nr_pages;
                    nr += 1;
                }
            }
            if nr == 0 {
                return;
            }

            let assigned = Self::assign_batch(&ranges[..nr], requested);
            let mut mapped = assigned;
            for (&range, origin) in ranges[..nr].iter().zip(origins) {
                let n = mapped.min(range.nr_pages);
                self.finish_assignment(range, origin, n);
                mapped -= n;
            }
            if assigned < requested {
                return;
            }
            want -= requested;
        }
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
            self.return_backed(start, mapped, origin);
        }
        if range.nr_pages > 0 {
            self.available.lock().insert(range, origin);
        }
    }

    fn release_slots(start: Paddr, pages: usize) {
        for i in 0..pages {
            let slot = meta::get_slot(start + i * PAGE_SIZE).unwrap();
            // SAFETY: The balloon owns the busy slot exclusively and the
            // host mapping and descriptor links are present.
            unsafe { slot.mark_unused() };
        }
    }

    fn return_backed(&self, start: Paddr, pages: usize, origin: RangeOrigin) {
        Self::release_slots(start, pages);
        let size = pages * PAGE_SIZE;
        match origin {
            RangeOrigin::Startup => self.add_free_memory(start, size),
            RangeOrigin::Reclaimed => {
                self.shared.free_pages.fetch_add(pages, Ordering::Relaxed);
                self.buddy().dealloc(start, size);
            }
        }
    }

    // Candidates stay in the free count until we commit to reclaiming them.
    fn return_candidate(&self, start: Paddr, pages: usize) {
        Self::release_slots(start, pages);
        self.buddy().dealloc(start, pages * PAGE_SIZE);
    }

    fn take_free(&self, budget: usize) -> Option<MemoryRange> {
        let mut pages = 1 << budget.ilog2();
        while pages > 0 {
            let layout = Layout::from_size_align(pages * PAGE_SIZE, PAGE_SIZE).unwrap();
            if let Some(start) = self.buddy().alloc(layout) {
                return Some(MemoryRange {
                    start,
                    nr_pages: pages,
                });
            }
            pages /= 2;
        }
        None
    }

    // A frame can also be claimed directly by address. If any slot is
    // already owned, return only the runs we claimed on either side of it.
    fn claim_range(&self, range: MemoryRange) -> bool {
        let mut first = 0;
        for i in 0..range.nr_pages {
            let addr = range.start.checked_add(i * PAGE_SIZE);
            if addr.is_some_and(|addr| meta::MetaSlot::claim(addr).is_ok()) {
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
}

// Only vCPU 0 receives the balloon interrupt. A Busy request owns its
// pages until either submission fails or Linux publishes Done.
pub(crate) fn inflate() {
    let balloon = get();
    let shared = balloon.shared;
    let mut budget = {
        let mut available = balloon.available.lock();
        shared.collect(&mut available);
        let Some(budget) = shared.take_request() else {
            return;
        };
        budget
    };

    let mut nr = 0;
    let mut conflict = false;
    for entry in &shared.ranges {
        let free = shared.free_pages.load(Ordering::Relaxed);
        let limit = budget.min(free.saturating_sub(balloon.low));
        if limit == 0 {
            break;
        }
        let Some(range) = balloon.take_free(limit) else {
            break;
        };
        if !balloon.claim_range(range) {
            conflict = true;
            break;
        }
        if !shared.try_charge_reclaim(range.nr_pages, balloon.low) {
            balloon.return_candidate(range.start, range.nr_pages);
            break;
        }
        entry.store(range);
        budget -= range.nr_pages;
        nr += 1;
    }
    shared.nr_ranges.store(nr, Ordering::Release);
    // SAFETY: The selected slots are busy and absent from both lists.
    // After acceptance another CPU may collect the batch immediately.
    if !conflict && nr > 0 && unsafe { (abi::svc().mem_reclaim)() } == 0 {
        return;
    }
    shared.abort_request(balloon);
}
