// SPDX-License-Identifier: MPL-2.0

//! Preallocated request-tag set with allocation-free insertion and removal.

extern crate alloc;

use alloc::vec::Vec;

// Multiplicative mixing spreads sequential tags across the power-of-two table.
const TAG_HASH_MULTIPLIER: u64 = 0x9e37_79b9_7f4a_7c15;

pub(super) struct Tags {
    buckets: Vec<Option<u64>>,
    len: usize,
}

impl Tags {
    pub(super) fn try_new(depth: usize) -> Result<Self, alloc::collections::TryReserveError> {
        let mut buckets = Vec::new();
        buckets.try_reserve_exact((depth * 2).next_power_of_two())?;
        buckets.resize((depth * 2).next_power_of_two(), None);
        Ok(Self { buckets, len: 0 })
    }

    fn home(&self, tag: u64) -> usize {
        let mixed = (tag ^ (tag >> 32)).wrapping_mul(TAG_HASH_MULTIPLIER);
        mixed as usize & (self.buckets.len() - 1)
    }

    fn find(&self, tag: u64) -> usize {
        let mut index = self.home(tag);
        while self.buckets[index].is_some_and(|value| value != tag) {
            index = (index + 1) & (self.buckets.len() - 1);
        }
        index
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn contains(&self, tag: u64) -> bool {
        self.buckets[self.find(tag)].is_some()
    }

    pub(super) fn insert(&mut self, tag: u64) {
        let index = self.find(tag);
        assert!(self.buckets[index].is_none());
        self.buckets[index] = Some(tag);
        self.len += 1;
    }

    pub(super) fn remove(&mut self, tag: u64) {
        let mut hole = self.find(tag);
        assert!(self.buckets[hole].take().is_some());
        self.len -= 1;
        let mask = self.buckets.len() - 1;
        let mut next = (hole + 1) & mask;
        while let Some(value) = self.buckets[next] {
            let home = self.home(value);
            if (hole.wrapping_sub(home) & mask) < (next.wrapping_sub(home) & mask) {
                self.buckets[hole] = self.buckets[next].take();
                hole = next;
            }
            next = (next + 1) & mask;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Tags;

    #[test]
    fn collisions_and_reuse_preserve_live_tags() {
        let mut tags = Tags::try_new(8).unwrap();
        for tag in [0, 16, 32, 48, 64, u64::MAX] {
            tags.insert(tag);
        }
        for tag in [16, 48, 0, u64::MAX, 32, 64] {
            assert!(tags.contains(tag));
            tags.remove(tag);
            assert!(!tags.contains(tag));
        }
        assert_eq!(tags.len(), 0);
        for round in 0..1000 {
            tags.insert(round);
            tags.insert(round + 16);
            tags.remove(round);
            assert!(tags.contains(round + 16));
            tags.remove(round + 16);
        }
    }
}
