// SPDX-License-Identifier: MPL-2.0

//! Single-word ownership and pending-work handoff for bounded IRQ drains.

use core::sync::atomic::{AtomicU32, Ordering};

const DRAINING: u32 = 1;
const PENDING: u32 = 2;

pub(super) struct DrainState(AtomicU32);

impl DrainState {
    pub(super) const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    /// Claims draining, or records a callback for the current drainer.
    pub(super) fn begin(&self) -> bool {
        if self.0.fetch_or(DRAINING | PENDING, Ordering::AcqRel) & DRAINING != 0 {
            return false;
        }
        // Calls observed before this point are covered by the upcoming drain.
        self.0.fetch_and(!PENDING, Ordering::AcqRel);
        true
    }

    /// Releases ownership and reports callbacks that require another drain.
    pub(super) fn finish(&self) -> bool {
        // A contender is ordered on this same word: either this swap sees its
        // PENDING bit, or its RMW sees zero and elects it the next owner.
        self.0.swap(0, Ordering::AcqRel) & PENDING != 0
    }
}

#[cfg(test)]
mod tests {
    use super::DrainState;

    #[test]
    fn uncontended_drain_needs_no_continuation() {
        let state = DrainState::new();
        assert!(state.begin());
        assert!(!state.finish());
    }

    #[test]
    fn contender_is_preserved_across_owner_release() {
        let state = DrainState::new();
        assert!(state.begin());
        std::thread::scope(|scope| {
            scope.spawn(|| assert!(!state.begin())).join().unwrap();
        });
        assert!(state.finish());
        assert!(state.begin());
        assert!(!state.finish());
    }

    #[test]
    fn callback_after_release_becomes_owner() {
        let state = DrainState::new();
        assert!(state.begin());
        assert!(!state.finish());
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    assert!(state.begin());
                    assert!(!state.finish());
                })
                .join()
                .unwrap();
        });
    }
}
