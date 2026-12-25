// SPDX-License-Identifier: MPL-2.0

//! OSDK buddy and slab allocation over a resizable Kernelet grant.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

macro_rules! __log_prefix {
    () => {
        "heap: "
    };
}

#[path = "../../osdk/deps/heap-allocator/src/allocator.rs"]
mod allocator;
#[path = "../../osdk/deps/frame-allocator/src/cache.rs"]
mod cache;
#[path = "../../osdk/deps/frame-allocator/src/chunk.rs"]
mod chunk;
#[path = "../asterinas/cpu_local_allocator.rs"]
mod cpu_local_allocator;
mod grant;
#[path = "../../osdk/deps/frame-allocator/src/pools/mod.rs"]
mod pools;
#[path = "../../osdk/deps/frame-allocator/src/set.rs"]
mod set;
#[path = "../../osdk/deps/heap-allocator/src/slab_cache.rs"]
mod slab_cache;
#[path = "../../osdk/deps/heap-allocator/src/slab_counter.rs"]
mod slab_counter;

pub use allocator::{HeapAllocator, type_from_layout};
pub use cpu_local_allocator::{CpuLocalBox, alloc_cpu_local};
pub use grant::FrameAllocator;
pub use slab_counter::load_total_slab_size;
