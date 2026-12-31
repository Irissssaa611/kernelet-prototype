// SPDX-License-Identifier: MPL-2.0

//! vOSTD with the default OSDK allocators for the teaching kernels.

#![no_std]
#![deny(unsafe_code)]

pub use kernelet_allocators::FrameAllocator;
use kernelet_allocators::HeapAllocator;
pub use ostd::*;

#[ostd::global_frame_allocator]
static FRAME_ALLOCATOR: FrameAllocator = FrameAllocator;

#[ostd::global_heap_allocator]
static HEAP_ALLOCATOR: HeapAllocator = HeapAllocator;

#[ostd::global_heap_allocator_slot_map]
const fn slot_type_from_layout(layout: core::alloc::Layout) -> Option<ostd::mm::heap::SlotInfo> {
    kernelet_allocators::type_from_layout(layout)
}
