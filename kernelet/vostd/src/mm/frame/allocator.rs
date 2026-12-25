// SPDX-License-Identifier: MPL-2.0

//! Frame allocation and usage of the sandbox grant, including heap pages.

use core::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

mod balloon;

pub(crate) use balloon::inflate;
pub(super) use balloon::{allocator as get_global_frame_allocator, init};

pub(super) use super::alloc_api::registered_allocator;
pub use super::alloc_api::{FrameAllocOptions, GlobalFrameAllocator};
use crate::{cpu, cpu_local, irq, mm::PAGE_SIZE};

// Keep each vCPU's batched usage delta on its own cache line.
#[repr(align(64))]
struct UsageDelta(AtomicIsize);

cpu_local! {
    static USAGE_DELTA: UsageDelta = UsageDelta(AtomicIsize::new(0));
}

const USAGE_BATCH: isize = 32;
static USAGE_CURRENT: AtomicIsize = AtomicIsize::new(0);
static USAGE_PEAK: AtomicUsize = AtomicUsize::new(0);

/// Returns the maximum number of data pages, excluding the permanent slots.
pub fn total_frames() -> usize {
    (super::max_paddr() - super::min_paddr()) / PAGE_SIZE
}

fn exact_usage() -> usize {
    let mut sum = USAGE_CURRENT.load(Ordering::Relaxed);
    for cpu in cpu::all_cpus() {
        sum = sum.wrapping_add(USAGE_DELTA.get_on_cpu(cpu).0.load(Ordering::Relaxed));
    }
    sum.max(0) as usize
}

fn update_peak(candidate: usize) {
    let mut peak = USAGE_PEAK.load(Ordering::Relaxed);
    while candidate > peak {
        match USAGE_PEAK.compare_exchange_weak(
            peak,
            candidate,
            Ordering::Relaxed,
            Ordering::Relaxed,
        ) {
            Ok(_) => return,
            Err(actual) => peak = actual,
        }
    }
}

/// Charges pages handed to a caller, excluding internal cache refills.
fn report_allocated(pages: usize) {
    if pages as isize >= USAGE_BATCH {
        let new_cur = USAGE_CURRENT.fetch_add(pages as isize, Ordering::Relaxed) + pages as isize;
        update_peak(new_cur.max(0) as usize);
        return;
    }
    let guard = irq::disable_local();
    let delta = &USAGE_DELTA.get_with(&guard).0;
    let new_d = delta.fetch_add(pages as isize, Ordering::Relaxed) + pages as isize;
    if new_d >= USAGE_BATCH {
        let flushed = delta.swap(0, Ordering::Relaxed);
        let new_cur = USAGE_CURRENT.fetch_add(flushed, Ordering::Relaxed) + flushed;
        update_peak(new_cur.max(0) as usize);
    }
}

/// Stops charging pages returned by a caller, even if they remain cached.
fn report_deallocated(pages: usize) {
    if pages as isize >= USAGE_BATCH {
        USAGE_CURRENT.fetch_sub(pages as isize, Ordering::Relaxed);
        return;
    }
    let guard = irq::disable_local();
    let delta = &USAGE_DELTA.get_with(&guard).0;
    let new_d = delta.fetch_sub(pages as isize, Ordering::Relaxed) - pages as isize;
    if new_d <= -USAGE_BATCH {
        let flushed = delta.swap(0, Ordering::Relaxed);
        USAGE_CURRENT.fetch_add(flushed, Ordering::Relaxed);
    }
}

/// Returns the number of grant pages in use by frames and the heap.
pub fn frames_in_use() -> usize {
    let exact = exact_usage();
    update_peak(exact);
    exact
}

/// Returns the high-water mark of allocated pages since boot.
pub fn peak_frames_in_use() -> usize {
    let exact = exact_usage();
    update_peak(exact);
    USAGE_PEAK.load(Ordering::Relaxed).max(exact)
}
