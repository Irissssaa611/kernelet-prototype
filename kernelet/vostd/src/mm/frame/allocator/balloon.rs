// SPDX-License-Identifier: MPL-2.0

//! Data page transfers between the registered allocator and Linux.
//! The allocator sees only mapped pages. The balloon claims each slot
//! before Linux can remove its mapping and keeps it busy until remapped.

use core::{
    alloc::Layout,
    mem::offset_of,
    sync::atomic::{AtomicBool, AtomicIsize, AtomicUsize, Ordering},
};

use super::{super::meta, GlobalFrameAllocator};
use crate::{
    abi::{self, BootArgs, MemoryRange},
    cpu, cpu_local, irq,
    mm::{PAGE_SIZE, Paddr},
    sync::{LocalIrqDisabled, SpinLock},
};

mod blocks;
use blocks::{Blocks, RangeOrigin};

const MAX_RANGES: usize = 32;
const MAX_PAGES: usize = 4096;
const LOW_WATERMARK_DIVISOR: usize = 64;
const LOW_WATERMARK_MAX: usize = 1024;
const MIN_FREE_PAGES: usize = 16;
const FREE_BATCH: isize = 32;
const PHASE: usize = 3;
const BUSY: usize = 1;
const DONE: usize = 2;
const COUNT_SHIFT: usize = 2;

// Keep each vCPU's free-page delta on its own cache line.
#[repr(align(64))]
struct FreeDelta(AtomicIsize);

cpu_local! {
    static FREE_DELTA: FreeDelta = FreeDelta(AtomicIsize::new(0));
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

// Only vOSTD writes ranges. Linux copies them during mem_reclaim and
// publishes Done after the kernel flush and release of the last page.
// Cache-line separate free_pages from host-read/written fields.
#[repr(C, align(64))]
struct Shared {
    free_pages: AtomicIsize,
    _pad0: [u8; 64 - size_of::<AtomicIsize>()],
    low: AtomicUsize,
    // Bits 0 and 1 encode Empty (0), Busy (1) or Done (2). Higher bits
    // hold the next requested page count. Collecting Done preserves it.
    state: AtomicUsize,
    nr_ranges: AtomicUsize,
    _pad1: [u8; 64 - 3 * size_of::<AtomicUsize>()],
    ranges: [SharedRange; MAX_RANGES],
}

const _: () = {
    assert!(offset_of!(Shared, free_pages) == 0);
    assert!(offset_of!(Shared, low) == 64);
    assert!(offset_of!(Shared, state) == 72);
    assert!(offset_of!(Shared, nr_ranges) == 80);
    assert!(offset_of!(Shared, ranges) == 128);
    assert!(size_of::<Shared>() == 128 + MAX_RANGES * size_of::<MemoryRange>());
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
            balloon.return_backed(range.start, range.nr_pages, RangeOrigin::Reclaimed, false);
        }
        self.state.store(0, Ordering::Release);
    }
}

struct Balloon {
    shared: &'static Shared,
    available: SpinLock<Blocks, LocalIrqDisabled>,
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

/// # Safety
///
/// Call once at boot with exclusive access to the data pages, excluding the metadata array.
/// All three addresses must be page aligned and satisfy `first < backed_end <= end`.
/// Pages in `[first, backed_end)` must be mapped with zeroed unused slots.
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
        is_refilling_to_watermark: AtomicBool::new(false),
        // Cap the reserve at 4 MiB. A refill targets twice this level.
        low: (super::total_frames() / LOW_WATERMARK_DIVISOR)
            .clamp(MIN_FREE_PAGES, LOW_WATERMARK_MAX),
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
                    let _ = super::frames_in_use();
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
        let pages = pages as isize;
        if pages >= FREE_BATCH {
            self.shared.free_pages.fetch_sub(pages, Ordering::Relaxed);
            return;
        }
        let guard = irq::disable_local();
        let delta = &FREE_DELTA.get_with(&guard).0;
        let new_d = delta.fetch_sub(pages, Ordering::Relaxed) - pages;
        if new_d <= -FREE_BATCH {
            let flushed = delta.swap(0, Ordering::Relaxed);
            self.shared.free_pages.fetch_add(flushed, Ordering::Relaxed);
        }
    }

    fn add_free(&self, pages: usize) {
        let pages = pages as isize;
        if pages >= FREE_BATCH {
            self.shared.free_pages.fetch_add(pages, Ordering::Relaxed);
            return;
        }
        let guard = irq::disable_local();
        let delta = &FREE_DELTA.get_with(&guard).0;
        let new_d = delta.fetch_add(pages, Ordering::Relaxed) + pages;
        if new_d >= FREE_BATCH {
            let flushed = delta.swap(0, Ordering::Relaxed);
            self.shared.free_pages.fetch_add(flushed, Ordering::Relaxed);
        }
    }

    fn flush_all_free(&self) -> isize {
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

    fn maybe_refill_watermark(&self) {
        let guard = irq::disable_local();
        let delta = &FREE_DELTA.get_with(&guard).0;
        let local = delta.load(Ordering::Relaxed);
        let approx = self.shared.free_pages.load(Ordering::Relaxed) + local;
        if approx >= self.low as isize {
            return;
        }
        drop(guard);
        if self.is_refilling_to_watermark.swap(true, Ordering::Acquire) {
            return;
        }
        let exact = self.flush_all_free();
        if exact < self.low as isize {
            self.deflate((self.low * 2).saturating_sub(exact.max(0) as usize));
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
            available.take_aligned_run(order_pages)
        };
        let Some((range, origin)) = run else {
            // Pull the largest unbacked ranges first so they can satisfy or
            // coalesce toward the request rather than consuming 1-page holes.
            return self.deflate_with(order_pages, true) > 0;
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
        let mapped = order_pages - remaining;
        self.finish_assignment(range, origin, mapped);
        mapped > 0
    }

    fn deflate(&self, want: usize) {
        self.deflate_with(want, false);
    }

    fn deflate_with(&self, mut want: usize, largest_first: bool) -> usize {
        let mut total_mapped = 0;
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
                    let take = if largest_first {
                        available.take_largest(limit - requested)
                    } else {
                        available.take(limit - requested)
                    };
                    let Some((range, origin)) = take else {
                        break;
                    };
                    ranges[nr] = range;
                    origins[nr] = origin;
                    requested += range.nr_pages;
                    nr += 1;
                }
            }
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
            self.return_backed(start, mapped, origin, true);
        }
        if range.nr_pages > 0 {
            self.available.lock().insert(range, origin);
        }
    }

    fn release_slots(start: Paddr, pages: usize, prezeroed: bool) {
        for i in 0..pages {
            let slot = meta::get_slot(start + i * PAGE_SIZE).unwrap();
            // SAFETY: The balloon owns the busy slot exclusively. When
            // prezeroed is true, Linux mapped a freshly `__GFP_ZERO` page.
            unsafe {
                if prezeroed {
                    slot.mark_unused_zeroed();
                } else {
                    slot.mark_unused();
                }
            }
        }
    }

    fn return_backed(&self, start: Paddr, pages: usize, origin: RangeOrigin, prezeroed: bool) {
        Self::release_slots(start, pages, prezeroed);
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
        Self::release_slots(start, pages, false);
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

// Runs on whichever carrier receives the balloon interrupt. A Busy request
// owns its pages until either submission fails or Linux publishes Done.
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
    for entry in &shared.ranges {
        let free = balloon.flush_all_free();
        let limit = budget
            .min(free.max(0) as usize)
            .min((free - balloon.low as isize).max(0) as usize);
        if limit == 0 {
            break;
        }
        let Some(range) = balloon.take_free(limit) else {
            break;
        };
        if !balloon.claim_range(range) {
            // Stop collecting on a direct-address conflict, keeping any
            // valid ranges already reserved for this request.
            break;
        }
        balloon.flush_all_free();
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
    // An empty call wakes any waiting shrinker without queuing work.
    // After acceptance another CPU may collect the batch immediately.
    if unsafe { (abi::svc().mem_reclaim)() } == 0 {
        return;
    }
    shared.abort_request(balloon);
}
