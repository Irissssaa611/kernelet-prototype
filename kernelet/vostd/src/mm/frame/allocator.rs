// SPDX-License-Identifier: MPL-2.0

//! Frame allocation and usage of the sandbox grant, including heap pages.

use core::sync::atomic::{AtomicIsize, AtomicUsize, Ordering};

mod balloon;

pub(crate) use balloon::inflate;
pub(super) use balloon::{allocator as get_global_frame_allocator, init};

pub(super) use super::alloc_api::registered_allocator;
pub use super::alloc_api::{FrameAllocOptions, GlobalFrameAllocator};
use crate::{
    cpu::{self, local::CpuLocal},
    cpu_local, irq,
    mm::PAGE_SIZE,
    sync::{LocalIrqDisabled, SpinLock},
};

// Keep each vCPU's batched counter delta on its own cache line.
#[repr(align(64))]
pub(super) struct BatchedDelta(pub(super) AtomicIsize);

impl BatchedDelta {
    pub(super) const fn new() -> Self {
        Self(AtomicIsize::new(0))
    }
}

pub(super) fn add_batched_delta(
    global: &AtomicIsize,
    local: &CpuLocal<BatchedDelta>,
    delta: isize,
    batch: isize,
    flush_lock: Option<&SpinLock<(), LocalIrqDisabled>>,
) -> Option<isize> {
    if delta.unsigned_abs() >= batch as usize {
        let _flush_guard = flush_lock.map(SpinLock::lock);
        return Some(global.fetch_add(delta, Ordering::Relaxed) + delta);
    }
    let guard = irq::disable_local();
    let local_delta = &local.get_with(&guard).0;
    let new_delta = local_delta.fetch_add(delta, Ordering::Relaxed) + delta;
    if new_delta.unsigned_abs() < batch as usize {
        return None;
    }
    let _flush_guard = flush_lock.map(SpinLock::lock);
    let flushed = local_delta.swap(0, Ordering::Relaxed);
    Some(global.fetch_add(flushed, Ordering::Relaxed) + flushed)
}

cpu_local! {
    static USAGE_DELTA: BatchedDelta = BatchedDelta::new();
}

const USAGE_BATCH_PAGES: isize = 32;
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
    if let Some(new_cur) = add_batched_delta(
        &USAGE_CURRENT,
        &USAGE_DELTA,
        pages as isize,
        USAGE_BATCH_PAGES,
        None,
    ) {
        update_peak(new_cur.max(0) as usize);
    }
}

/// Stops charging pages returned by a caller, even if they remain cached.
fn report_deallocated(pages: usize) {
    let _ = add_batched_delta(
        &USAGE_CURRENT,
        &USAGE_DELTA,
        -(pages as isize),
        USAGE_BATCH_PAGES,
        None,
    );
}

pub(super) fn record_peak_usage() {
    update_peak(exact_usage());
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
