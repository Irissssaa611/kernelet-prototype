// SPDX-License-Identifier: MPL-2.0

//! Controlling the balancing between CPU-local free pools and the global free pool.

use ostd::{
    cpu::num_cpus,
    mm::{PAGE_SIZE, Paddr},
};

use super::{BuddyOrder, BuddySet, MAX_LOCAL_BUDDY_ORDER, OnDemandGlobalLock};
use crate::chunk;

/// Controls the expected size of cache for each CPU-local free pool.
///
/// The expected size will be the size of `GLOBAL_POOL` divided by the number
/// of the CPUs, and then divided by this constant.
const CACHE_EXPECTED_PORTION: usize = 2;

/// Returns the expected size of cache for each CPU-local free pool.
///
/// It depends on the size of the global free pool.
fn cache_expected_size(global_size: usize) -> usize {
    // A sub-page transfer has no buddy order, even under memory pressure.
    global_size / PAGE_SIZE / num_cpus() / CACHE_EXPECTED_PORTION * PAGE_SIZE
}

/// Controls the minimal size of cache for each CPU-local free pool.
///
/// The minimal will be the expected size divided by this constant.
const CACHE_MINIMAL_PORTION: usize = 8;

/// Returns the minimal size of cache for each CPU-local free pool.
///
/// It depends on the size of the global free pool.
fn cache_minimal_size(global_size: usize) -> usize {
    cache_expected_size(global_size) / CACHE_MINIMAL_PORTION
}

/// Controls the maximal size of cache for each CPU-local free pool.
///
/// The maximal will be the expected size multiplied by this constant.
const CACHE_MAXIMAL_MULTIPLIER: usize = 2;

/// Returns the maximal size of cache for each CPU-local free pool.
///
/// It depends on the size of the global free pool.
fn cache_maximal_size(global_size: usize) -> usize {
    cache_expected_size(global_size) * CACHE_MAXIMAL_MULTIPLIER
}

/// Balances a local cache and the global free pool.
pub(super) fn balance(
    local: &mut BuddySet<MAX_LOCAL_BUDDY_ORDER>,
    global: &mut OnDemandGlobalLock,
) {
    let global_size = global.get_global_size();

    let minimal_local_size = cache_minimal_size(global_size);
    let expected_local_size = cache_expected_size(global_size);
    let maximal_local_size = cache_maximal_size(global_size);

    let local_size = local.total_size();

    if local_size >= maximal_local_size {
        // Move local frames to the global pool.
        if local_size == 0 {
            return;
        }

        let expected_removal = local_size - expected_local_size;
        let lesser_order = chunk::lesser_order_of(expected_removal);

        balance_to(local, &mut *global.get(), lesser_order);
    } else if local_size < minimal_local_size {
        // Move global frames to the local pool.
        if global_size == 0 {
            return;
        }

        let expected_allocation = expected_local_size - local_size;
        let lesser_order = chunk::lesser_order_of(expected_allocation);

        balance_to(&mut *global.get(), local, lesser_order);
    }
}

/// Moves a free chunk from the source pool to the destination pool.
fn balance_to<const SOURCE_MAX_ORDER: BuddyOrder, const DEST_MAX_ORDER: BuddyOrder>(
    source: &mut BuddySet<SOURCE_MAX_ORDER>,
    destination: &mut BuddySet<DEST_MAX_ORDER>,
    order: BuddyOrder,
) {
    // Transfer one available chunk per balance. Under fragmentation, retry
    // each smaller order only once while holding the global lock.
    for order in (0..=order).rev() {
        let Some(addr) = source.alloc_chunk(order) else {
            continue;
        };
        if order >= DEST_MAX_ORDER {
            let inserted_order = DEST_MAX_ORDER - 1;
            split_to_order(addr, order, inserted_order).for_each(|addr| {
                destination.insert_chunk(addr, inserted_order);
            });
        } else {
            destination.insert_chunk(addr, order);
        }
        break;
    }
}

/// Splits a chunk into buddies small enough for the destination pool.
fn split_to_order(
    addr: Paddr,
    order: BuddyOrder,
    split_order: BuddyOrder,
) -> impl Iterator<Item = Paddr> {
    assert_eq!(addr % chunk::size_of_order(order), 0);

    let split_count = 1 << (order - split_order);
    let split_size = chunk::size_of_order(split_order);
    (0..split_count).map(move |i| addr + split_size * i)
}

#[cfg(ktest)]
mod test {
    use ostd::prelude::ktest;

    use super::*;

    #[ktest]
    fn split_to_order_works() {
        use alloc::{vec, vec::Vec};

        #[track_caller]
        fn assert_split_to_order(
            addr_frame_num: usize,
            order: BuddyOrder,
            split_order: BuddyOrder,
            expected: Vec<Paddr>,
        ) {
            let addr = addr_frame_num * PAGE_SIZE;
            let chunks: Vec<_> = split_to_order(addr, order, split_order).collect();

            let expected = expected
                .iter()
                .map(|addr| addr * PAGE_SIZE)
                .collect::<Vec<_>>();

            assert_eq!(chunks, expected);
        }

        assert_split_to_order(0, 3, 3, vec![0]);
        assert_split_to_order(0, 3, 2, vec![0, 4]);
        assert_split_to_order(0, 3, 1, vec![0, 2, 4, 6]);
        assert_split_to_order(0, 3, 0, vec![0, 1, 2, 3, 4, 5, 6, 7]);
    }
}
