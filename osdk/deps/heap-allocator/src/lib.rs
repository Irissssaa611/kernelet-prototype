// SPDX-License-Identifier: MPL-2.0

#![no_std]
#![doc = include_str!("../README.md")]
#![deny(unsafe_code)]

extern crate alloc;

macro_rules! __log_prefix {
    () => {
        "heap: "
    };
}

mod allocator;
mod cpu_local_allocator;
mod slab_cache;
mod slab_counter;
#[cfg(ktest)]
mod test;

pub use allocator::{HeapAllocator, type_from_layout};
pub use cpu_local_allocator::{CpuLocalBox, alloc_cpu_local};
pub use slab_counter::load_total_slab_size;
