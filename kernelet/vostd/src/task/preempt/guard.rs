// SPDX-License-Identifier: MPL-2.0

//! The preemption guard: real OSTD's type, whose count lives in the vCPU
//! record and, through the mirror, in the host's preemption count (see
//! [`super::cpu_local`]).

use super::cpu_local::IrqDelivery;
use crate::{sync::GuardTransfer, task::atomic_mode::InAtomicMode};

/// A guard for disabled preemption.
#[clippy::has_significant_drop]
#[must_use]
#[derive(Debug)]
pub struct DisabledPreemptGuard {
    delivery: IrqDelivery,
}

impl !Send for DisabledPreemptGuard {}
impl !Sync for DisabledPreemptGuard {}

// SAFETY: the guard masks this vCPU's virtual interrupts and raises the host's
// preemption count, which meets the second sufficient condition for atomic mode.
unsafe impl InAtomicMode for DisabledPreemptGuard {}

impl DisabledPreemptGuard {
    pub(crate) fn new(delivery: IrqDelivery) -> Self {
        super::cpu_local::inc_guard_count();
        Self { delivery }
    }
}

impl GuardTransfer for DisabledPreemptGuard {
    fn transfer_to(&mut self) -> Self {
        disable_preempt()
    }
}

impl Drop for DisabledPreemptGuard {
    fn drop(&mut self) {
        super::cpu_local::dec_guard_count(self.delivery);
    }
}

/// Disables preemption.
pub fn disable_preempt() -> DisabledPreemptGuard {
    DisabledPreemptGuard::new(IrqDelivery::Deliver)
}
