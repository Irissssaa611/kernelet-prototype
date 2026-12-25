// SPDX-License-Identifier: MPL-2.0

//! Frame allocation and usage of the sandbox grant, including heap pages.

use core::sync::atomic::{AtomicU64, Ordering};

mod balloon;

pub(crate) use balloon::inflate;
pub(super) use balloon::init;
pub use balloon::{balloon_allocator, register_buddy};

pub(super) use super::alloc_api::registered_allocator as get_global_frame_allocator;
pub use super::alloc_api::{FrameAllocOptions, GlobalFrameAllocator};
use crate::mm::PAGE_SIZE;

// A grant holds at most 2^20 pages. Publish the peak (high half) and
// current usage (low half) together, including on concurrent cache hits.
static USAGE: AtomicU64 = AtomicU64::new(0);
const PEAK_SHIFT: u32 = u32::BITS;

/// Returns the maximum number of data pages, excluding the permanent slots.
pub fn total_frames() -> usize {
    (super::max_paddr() - super::min_paddr()) / PAGE_SIZE
}

/// Charges pages handed to a caller, excluding internal cache refills.
fn report_allocated(pages: usize) {
    USAGE.update(Ordering::Relaxed, Ordering::Relaxed, |usage| {
        let used = u64::from(usage as u32) + pages as u64;
        let peak = (usage >> PEAK_SHIFT).max(used);
        (peak << PEAK_SHIFT) | used
    });
}

/// Stops charging pages returned by a caller, even if they remain cached.
fn report_deallocated(pages: usize) {
    let old = USAGE.fetch_sub(pages as u64, Ordering::Relaxed);
    debug_assert!((old as u32 as usize) >= pages);
}

/// Returns the number of grant pages in use by frames and the heap.
pub fn frames_in_use() -> usize {
    USAGE.load(Ordering::Relaxed) as u32 as usize
}

/// Returns the high-water mark of allocated pages since boot.
pub fn peak_frames_in_use() -> usize {
    (USAGE.load(Ordering::Relaxed) >> PEAK_SHIFT) as usize
}
