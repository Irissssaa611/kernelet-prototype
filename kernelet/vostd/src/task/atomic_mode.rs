// SPDX-License-Identifier: MPL-2.0

//! Atomic mode.
//!
//! Kernel code is in atomic mode when task preemption is disabled or local
//! interrupts are disabled. Both are facts in the vCPU record — a guard count and
//! a virtual interrupt flag — and both are conditions here, exactly as on bare
//! metal. While in atomic mode, switching tasks or switching to user space
//! panics.

/// Returns whether preemption or local interrupts are disabled.
///
/// Call before taking a lock when selecting between inline sleepable work and
/// deferring it. The result describes the current context, not a held guard.
pub fn in_atomic_mode() -> bool {
    let (guard_count, irq_off) = super::preempt::cpu_local::atomic_state();
    guard_count != 0 || irq_off
}

/// Marks a function as one that might sleep.
///
/// Panics if executed in atomic mode.
#[inline]
#[track_caller]
pub fn might_sleep() {
    let (guard_count, irq_off) = super::preempt::cpu_local::atomic_state();
    if guard_count != 0 || irq_off {
        panic!(
            "this function might break atomic mode (guards = {}, interrupts masked = {}; last masked at {:?})",
            guard_count,
            irq_off,
            crate::irq::last_mask()
        );
    }
}

/// Checks that the caller can sleep once this vCPU has a current task.
#[track_caller]
pub(crate) fn might_sleep_or_in_bootstrap() {
    if !crate::in_bootstrap_context() {
        might_sleep();
    }
}

/// A context switch or idle report ends an RCU read-side interval, even during boot.
#[track_caller]
pub(crate) fn assert_quiescent() {
    assert_eq!(super::preempt::cpu_local::get_guard_count(), 0);
    assert!(!crate::irq::has_local_guard());
    might_sleep_or_in_bootstrap();
}

/// A marker trait for guard types that enforce the atomic mode.
///
/// # Safety
///
/// The implementer must ensure that the atomic mode is maintained while the
/// guard type is alive.
pub unsafe trait InAtomicMode: core::fmt::Debug {}

/// Abstracts any type from which one can obtain a reference to an atomic-mode
/// guard.
pub trait AsAtomicModeGuard {
    /// Returns a guard for the atomic mode.
    fn as_atomic_mode_guard(&self) -> &dyn InAtomicMode;
}

impl<G: InAtomicMode> AsAtomicModeGuard for G {
    fn as_atomic_mode_guard(&self) -> &dyn InAtomicMode {
        self
    }
}

impl AsAtomicModeGuard for dyn InAtomicMode + '_ {
    fn as_atomic_mode_guard(&self) -> &dyn InAtomicMode {
        self
    }
}
