// SPDX-License-Identifier: MPL-2.0

//! Frame-grant statistics for the guest's sysinfo and procfs.

use ostd::mm::{PAGE_SIZE, frame::allocator};

pub(crate) fn mem_total() -> usize {
    allocator::total_frames() * PAGE_SIZE
}

pub(crate) fn mem_free() -> usize {
    (allocator::total_frames() - allocator::frames_in_use()) * PAGE_SIZE
}

/// Peak bytes allocated from the guest frame grant since boot.
pub(crate) fn mem_grant_peak_bytes() -> usize {
    allocator::peak_frames_in_use() * PAGE_SIZE
}

pub(crate) fn mem_slab() -> usize {
    // The endovisor supplies the vOSTD heap separately from the frame grant.
    0
}
