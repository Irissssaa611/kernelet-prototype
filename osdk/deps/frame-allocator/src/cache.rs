// SPDX-License-Identifier: MPL-2.0

//! A fixed-size local cache for frame allocation.

use core::alloc::Layout;

use ostd::mm::{PAGE_SIZE, Paddr};

use super::pools::{self, LocalPool};

/// The free memory held by one CPU, including its local buddies.
pub(super) struct LocalAllocator {
    pool: LocalPool,
    cache1: CacheArray<1, 12>,
    cache2: CacheArray<2, 6>,
    cache3: CacheArray<3, 6>,
    cache4: CacheArray<4, 6>,
}

impl LocalAllocator {
    pub(super) const fn new() -> Self {
        Self {
            pool: LocalPool::new_empty(),
            cache1: CacheArray::new(),
            cache2: CacheArray::new(),
            cache3: CacheArray::new(),
            cache4: CacheArray::new(),
        }
    }

    pub(super) fn alloc(&mut self, layout: Layout) -> Option<Paddr> {
        if layout.align() > PAGE_SIZE {
            return pools::alloc(&mut self.pool, layout);
        }
        match layout.size() / PAGE_SIZE {
            1 => self.cache1.alloc(&mut self.pool),
            2 => self.cache2.alloc(&mut self.pool),
            3 => self.cache3.alloc(&mut self.pool),
            4 => self.cache4.alloc(&mut self.pool),
            _ => pools::alloc(&mut self.pool, layout),
        }
    }

    pub(super) fn dealloc(&mut self, addr: Paddr, size_bytes: usize) {
        match size_bytes / PAGE_SIZE {
            1 => self.cache1.dealloc(&mut self.pool, addr),
            2 => self.cache2.dealloc(&mut self.pool, addr),
            3 => self.cache3.dealloc(&mut self.pool, addr),
            4 => self.cache4.dealloc(&mut self.pool, addr),
            _ => pools::dealloc(&mut self.pool, core::iter::once((addr, size_bytes))),
        }
    }

    /// Returns every cached segment and local buddy to the global pool.
    pub(super) fn drain(&mut self) {
        let segments = self
            .cache1
            .drain()
            .chain(self.cache2.drain())
            .chain(self.cache3.drain())
            .chain(self.cache4.drain());
        pools::drain(&mut self.pool, segments);
    }
}

/// A fixed-size local cache for frame allocation.
///
/// Each cache array contains at most `COUNT` segments. Each segment contains
/// `NR_CONT_FRAMES` contiguous frames.
struct CacheArray<const NR_CONT_FRAMES: usize, const COUNT: usize> {
    inner: [Paddr; COUNT],
    len: usize,
}

impl<const NR_CONT_FRAMES: usize, const COUNT: usize> CacheArray<NR_CONT_FRAMES, COUNT> {
    const BATCH_SEGMENTS: usize = COUNT * 2 / 3;

    const fn new() -> Self {
        Self {
            inner: [0; COUNT],
            len: 0,
        }
    }

    /// The size of the segments that this cache manages.
    const fn segment_size_bytes() -> usize {
        NR_CONT_FRAMES * PAGE_SIZE
    }

    /// Allocates a segment of frames.
    ///
    /// On a miss, try to refill a batch, then just the requested segment.
    fn alloc(&mut self, pool: &mut LocalPool) -> Option<Paddr> {
        if let Some(frame) = self.pop_front() {
            return Some(frame);
        }

        let layout_fn =
            |count| Layout::from_size_align(count * Self::segment_size_bytes(), PAGE_SIZE).unwrap();
        let Some(allocated) = pools::alloc(pool, layout_fn(Self::BATCH_SEGMENTS)) else {
            // A whole refill can fail even when the requested segment fits.
            return pools::alloc(pool, layout_fn(1));
        };

        // `rev()` keeps future allocations contiguous from lower to higher
        // addresses. This increases the likelihood that they can be merged,
        // for example, when performing device operations.
        for i in (1..Self::BATCH_SEGMENTS).rev() {
            self.push_front(allocated + i * Self::segment_size_bytes());
        }

        Some(allocated)
    }

    /// Deallocates a segment of frames.
    ///
    /// It may deallocate directly to this cache. If the cache is full, it will
    /// return a batch to the buddy allocator.
    fn dealloc(&mut self, pool: &mut LocalPool, addr: Paddr) {
        if self.push_front(addr).is_none() {
            let segments = core::iter::once((addr, Self::segment_size_bytes()))
                .chain(self.drain().take(Self::BATCH_SEGMENTS));
            pools::dealloc(pool, segments);
        };
    }

    fn drain(&mut self) -> impl Iterator<Item = (Paddr, usize)> {
        core::iter::from_fn(|| {
            self.pop_front()
                .map(|addr| (addr, Self::segment_size_bytes()))
        })
    }

    fn push_front(&mut self, frame: Paddr) -> Option<()> {
        if self.len == COUNT {
            return None;
        }

        self.inner[self.len] = frame;
        self.len += 1;
        Some(())
    }

    fn pop_front(&mut self) -> Option<Paddr> {
        if self.len == 0 {
            return None;
        }

        let frame = self.inner[self.len - 1];
        self.len -= 1;
        Some(frame)
    }
}
