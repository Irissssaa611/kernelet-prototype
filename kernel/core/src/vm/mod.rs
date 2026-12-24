// SPDX-License-Identifier: MPL-2.0

//! Virtual memory (VM).
//!
//! There are two primary VM abstractions:
//!  * The VMAR (used to be Virtual Memory Address Region, now an orphan
//!    initialism) represents the entire virtual address space of a process;
//!  * The VMO (Virtual Memory Object) is a set of logically contiguous memory
//!    frames that can be mapped into one virtual address range. Frames in a
//!    VMO can be non-contiguous in physical memory.

pub mod page_cache;
pub(crate) mod perms;
pub mod vmar;

#[cfg(feature = "kernelet")]
use kernelet_allocators::{self as heap_allocator, FrameAllocator, HeapAllocator};
#[cfg(feature = "native")]
use osdk_frame_allocator::FrameAllocator;
#[cfg(feature = "native")]
use osdk_heap_allocator::{self as heap_allocator, HeapAllocator};

#[ostd::global_frame_allocator]
static FRAME_ALLOCATOR: FrameAllocator = FrameAllocator;

#[ostd::global_heap_allocator]
static HEAP_ALLOCATOR: HeapAllocator = HeapAllocator;

#[ostd::global_heap_allocator_slot_map]
const fn slot_type_from_layout(layout: core::alloc::Layout) -> Option<ostd::mm::heap::SlotInfo> {
    heap_allocator::type_from_layout(layout)
}

/// Total bytes committed to slab caches, reported as `Slab` in `/proc/meminfo`.
pub(crate) fn mem_slab() -> usize {
    heap_allocator::load_total_slab_size()
}

cfg_select! {
    feature = "kernelet" => {
        #[path = "../../../../kernelet/asterinas/memory.rs"]
        mod kernelet;
        pub(crate) use kernelet::{mem_free, mem_grant_peak_bytes, mem_total};
    }
    _ => {
        pub(crate) use osdk_frame_allocator::load_total_free_size as mem_free;

        /// Total physical memory in the entire system in bytes.
        pub(crate) fn mem_total() -> usize {
            use ostd::boot::{boot_info, memory_region::MemoryRegionType};

            let regions = &boot_info().memory_regions;
            regions
                .iter()
                .filter(|region| region.typ() == MemoryRegionType::Usable)
                .map(|region| region.len())
                .sum::<usize>()
        }
    }
}

pub(super) fn init_in_first_kthread() {
    page_cache::init_in_first_kthread();
}
