// SPDX-License-Identifier: MPL-2.0

//! Local interrupt control, and where in the machine we are.
//!
//! A kernelet cannot disable the host processor's interrupts, and must not: the
//! host's timer, its IPIs and its device interrupts are none of the sandbox's
//! business. A separate flag in the vCPU record masks virtual interrupt
//! delivery. Both kinds of guard pin a guest task to its vCPU. Only an
//! IRQ guard excludes virtual interrupt handlers.

use core::sync::atomic::Ordering;

use crate::{
    sync::GuardTransfer,
    task::{atomic_mode::InAtomicMode, preempt::cpu_local},
    vcpu,
};

/// Disables this virtual CPU's interrupts.
///
/// Returns a guard that re-enables them when dropped, correctly when nested.
#[track_caller]
pub fn disable_local() -> DisabledLocalIrqGuard {
    DisabledLocalIrqGuard::new()
}

/// Returns the last location where an IRQ guard masked this vCPU, if recorded.
pub(crate) fn last_mask() -> Option<&'static core::panic::Location<'static>> {
    let p = vcpu::try_vrec()?.last_irq_mask.load(Ordering::Relaxed);
    // SAFETY: only `&'static Location`s are stored.
    if p.is_null() {
        None
    } else {
        Some(unsafe { &*p })
    }
}

/// A guard for disabled virtual interrupts.
#[clippy::has_significant_drop]
#[must_use]
#[derive(Debug)]
pub struct DisabledLocalIrqGuard {
    _private: (),
}

impl !Send for DisabledLocalIrqGuard {}
impl !Sync for DisabledLocalIrqGuard {}

pub(crate) fn has_local_guard() -> bool {
    cpu_local::has_irq_guard()
}

// SAFETY: every live guard contributes a hold on this vCPU's interrupt mask.
unsafe impl InAtomicMode for DisabledLocalIrqGuard {}

impl DisabledLocalIrqGuard {
    #[track_caller]
    fn new() -> Self {
        if let Some(rec) = vcpu::try_vrec()
            && cpu_local::inc_irq_guard_count(rec)
        {
            rec.last_irq_mask.store(
                core::ptr::from_ref(core::panic::Location::caller()).cast_mut(),
                Ordering::Relaxed,
            );
        }
        Self { _private: () }
    }

    /// Takes ownership of the guard forgotten by the scheduler on this vCPU.
    ///
    /// # Safety
    ///
    /// Exactly one live guard must have been transferred through the context switch.
    pub(crate) unsafe fn from_switch() -> Self {
        Self { _private: () }
    }
}

impl GuardTransfer for DisabledLocalIrqGuard {
    fn transfer_to(&mut self) -> Self {
        Self::new()
    }
}

impl Drop for DisabledLocalIrqGuard {
    fn drop(&mut self) {
        cpu_local::dec_irq_guard_count();
    }
}

mod level;
pub use level::InterruptLevel;

pub(crate) fn enter(f: impl FnOnce(), privilege: crate::cpu::PrivilegeLevel) {
    level::enter(f, privilege);
}

type BottomHalf = fn(DisabledLocalIrqGuard, u8) -> DisabledLocalIrqGuard;
static BOTTOM_HALF: spin::Once<BottomHalf> = spin::Once::new();

// The guest software interrupt dispatcher uses the x86 timer vector for ticks.
pub(crate) const TIMER_VECTOR: u8 = 0x20;
// A distinct synthetic vector accounts for device-line delivery.
pub(crate) const DEVICE_LINE_VECTOR: u8 = 0x21;

/// Installs the instance-wide interrupt bottom half for every vCPU.
/// The first registration supplies the handler for the lifetime of the instance.
pub fn register_bottom_half_handler_l1(handler_fn: BottomHalf) {
    BOTTOM_HALF.call_once(|| handler_fn);
}

/// Ignores the second-level bottom-half callback.
/// The endovisor serializes virtual interrupts on each vCPU.
pub fn register_bottom_half_handler_l2(_handler_fn: fn(u8)) {}

/// Runs the first-level bottom half, which wakes the softirq daemon if work is pending.
pub(crate) fn run_bottom_half(irq_num: u8) {
    if let Some(handler_fn) = BOTTOM_HALF.get() {
        drop(handler_fn(disable_local(), irq_num));
    }
}

mod line;
pub use line::{IRQ_LINES, IrqCallbackFunction, IrqLine};
pub(crate) use line::{dispatch as dispatch_lines, init_lines};
