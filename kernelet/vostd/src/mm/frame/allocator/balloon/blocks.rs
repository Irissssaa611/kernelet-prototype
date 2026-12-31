// SPDX-License-Identifier: MPL-2.0

//! Intrusive ranges of unmapped addresses. The balloon owns only slots,
//! so removing a node must never construct or drop a data frame.

use core::sync::atomic::Ordering;

use super::{MemoryRange, PAGE_SIZE, Paddr, meta};

// Ordinary frame list IDs use only the lower half of the ID space.
// Only the balloon may inspect the corresponding storage, under its lock.
const HEAD: u32 = u32::MAX;
const TAIL: u32 = HEAD - 1;

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum RangeOrigin {
    /// Never registered with the buddy allocator. Use `add_free_memory()`.
    Startup,
    /// Obtained through `alloc()`. Return with `dealloc()`.
    Reclaimed,
}

#[derive(Clone, Copy)]
struct Block {
    prev: Paddr,
    next: Paddr,
    pages: usize,
    origin: RangeOrigin,
}

const _: () = {
    assert!(size_of::<Block>() <= meta::FRAME_METADATA_MAX_SIZE);
    assert!(align_of::<Block>() <= align_of::<meta::MetaSlot>());
};

// One bit per possible order in the page number space.
const ORDERS: usize = (usize::BITS - PAGE_SIZE.trailing_zeros()) as usize;

pub(super) struct Blocks {
    first: [Paddr; ORDERS],
    nonempty: usize,
}

impl Default for Blocks {
    fn default() -> Self {
        Self {
            first: [0; ORDERS],
            nonempty: 0,
        }
    }
}

// If the largest power of two fits only without alignment, half of it
// always fits with alignment, regardless of the starting page.
fn aligned_order(start: Paddr, pages: usize) -> usize {
    let order = pages.ilog2() as usize;
    let size = 1 << order;
    let suffix = (start / PAGE_SIZE + pages) % size;
    order - usize::from(pages - suffix < size)
}

fn slot(addr: Paddr) -> &'static meta::MetaSlot {
    meta::get_slot(addr).unwrap()
}

impl Blocks {
    pub(super) fn is_empty(&self) -> bool {
        self.nonempty == 0
    }

    pub(super) fn insert(&mut self, range: MemoryRange, origin: RangeOrigin) {
        let mut start = range.start;
        let mut end = start + range.nr_pages * PAGE_SIZE;
        if let Some(left) = self.head(start - PAGE_SIZE) {
            let block = self.block(left);
            if block.origin == origin && left + block.pages * PAGE_SIZE == start {
                self.unlink(left);
                start = left;
            }
        }
        if self.head(end) == Some(end) && self.block(end).origin == origin {
            end += self.unlink(end).pages * PAGE_SIZE;
        }
        self.push(start, (end - start) / PAGE_SIZE, origin);
    }

    pub(super) fn take(&mut self, limit_pages: usize) -> Option<(MemoryRange, RangeOrigin)> {
        if self.nonempty == 0 {
            return None;
        }
        // Consume smaller holes first to preserve large aligned runs.
        let order = self.nonempty.trailing_zeros() as usize;
        Some(self.take_from(self.first[order], limit_pages, 0))
    }

    pub(super) fn take_largest(
        &mut self,
        limit_pages: usize,
    ) -> Option<(MemoryRange, RangeOrigin)> {
        if self.nonempty == 0 {
            return None;
        }
        let order = (usize::BITS - 1 - self.nonempty.leading_zeros()) as usize;
        Some(self.take_from(self.first[order], limit_pages, 0))
    }

    // Find the smallest suitable order without walking the lists with IRQs off.
    pub(super) fn take_aligned_run(
        &mut self,
        order_pages: usize,
    ) -> Option<(MemoryRange, RangeOrigin)> {
        debug_assert!(order_pages.is_power_of_two());
        let candidates = self.nonempty & !(order_pages - 1);
        if candidates == 0 {
            return None;
        }
        let head = self.first[candidates.trailing_zeros() as usize];
        let suffix = (head / PAGE_SIZE + self.block(head).pages) % order_pages;
        Some(self.take_from(head, order_pages, suffix))
    }

    fn head(&self, addr: Paddr) -> Option<Paddr> {
        let slot = meta::get_slot(addr).ok()?;
        match slot.in_list.load(Ordering::Relaxed) {
            HEAD => Some(addr),
            // SAFETY: The tail tag is installed together with the head address
            // and removed under the same lock before any transfer.
            TAIL => Some(unsafe { slot.storage.get().cast::<Paddr>().read() }),
            _ => None,
        }
    }

    fn block(&self, head: Paddr) -> &Block {
        let slot = slot(head);
        debug_assert_eq!(slot.in_list.load(Ordering::Relaxed), HEAD);
        // SAFETY: A head tag identifies an initialized Block. The list lock
        // protects the slot, which stays busy even when the page is unmapped.
        unsafe { &*slot.storage.get().cast::<Block>() }
    }

    fn block_mut(&mut self, head: Paddr) -> &mut Block {
        let slot = slot(head);
        debug_assert_eq!(slot.in_list.load(Ordering::Relaxed), HEAD);
        // SAFETY: As in block(), with exclusive access to the list.
        unsafe { &mut *slot.storage.get().cast::<Block>() }
    }

    fn unlink(&mut self, head: Paddr) -> Block {
        let block = *self.block(head);
        if block.prev == 0 {
            let order = aligned_order(head, block.pages);
            self.first[order] = block.next;
            if block.next == 0 {
                self.nonempty &= !(1 << order);
            }
        } else {
            self.block_mut(block.prev).next = block.next;
        }
        if block.next != 0 {
            self.block_mut(block.next).prev = block.prev;
        }
        slot(head).in_list.store(0, Ordering::Relaxed);
        if block.pages > 1 {
            slot(head + (block.pages - 1) * PAGE_SIZE)
                .in_list
                .store(0, Ordering::Relaxed);
        }
        block
    }

    fn push(&mut self, start: Paddr, pages: usize, origin: RangeOrigin) {
        let order = aligned_order(start, pages);
        let block = Block {
            prev: 0,
            next: self.first[order],
            pages,
            origin,
        };
        let head = slot(start);
        debug_assert_eq!(head.ref_count.load(Ordering::Relaxed), 0);
        debug_assert_eq!(head.in_list.load(Ordering::Relaxed), 0);
        // SAFETY: All pages in this range are exclusively claimed. Both
        // records fit in the aligned storage and have no destructor.
        unsafe { head.storage.get().cast::<Block>().write(block) };
        head.in_list.store(HEAD, Ordering::Relaxed);
        if pages > 1 {
            let tail = slot(start + (pages - 1) * PAGE_SIZE);
            // SAFETY: This tail is distinct from the head and exclusively held.
            unsafe { tail.storage.get().cast::<Paddr>().write(start) };
            tail.in_list.store(TAIL, Ordering::Relaxed);
        }
        if block.next != 0 {
            self.block_mut(block.next).prev = start;
        }
        self.first[order] = start;
        self.nonempty |= 1 << order;
    }

    fn take_from(
        &mut self,
        head: Paddr,
        limit_pages: usize,
        suffix: usize,
    ) -> (MemoryRange, RangeOrigin) {
        let block = self.unlink(head);
        let pages = block.pages - suffix;
        if suffix > 0 {
            self.push(head + pages * PAGE_SIZE, suffix, block.origin);
        }
        let nr_pages = limit_pages.min(pages);
        let remaining = pages - nr_pages;
        if remaining > 0 {
            self.push(head, remaining, block.origin);
        }
        let start = head + remaining * PAGE_SIZE;
        (MemoryRange { start, nr_pages }, block.origin)
    }
}
