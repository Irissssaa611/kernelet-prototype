// SPDX-License-Identifier: MPL-2.0

//! Guest scheduling and virtual interrupt delivery are independent.
//! Bits 0..30 of `preempt_info` count guards and bit 31 is `!need_preempt`.
//! A tick can request a switch under a guard. Single-instruction updates
//! preserve the request until the guest scheduler can act on it.

use core::{arch::asm, sync::atomic::Ordering};

use crate::{abi::VcpuRec, vcpu};

mod irq;

const IRQ_EXPLICIT: u32 = 1 << 31;
const NEED_PREEMPT_MASK: u32 = 1 << 31;
const GUARD_COUNT_MASK: u32 = (1 << 31) - 1;

/// The initial value: no guards, no preemption wanted.
pub(crate) const PREEMPT_INFO_INIT: u32 = NEED_PREEMPT_MASK;

#[inline(always)]
fn load() -> u32 {
    let Some(rec) = vcpu::try_vrec() else {
        return PREEMPT_INFO_INIT;
    };
    // SAFETY: This vCPU owns the aligned word. An IRQ can update it between reads.
    unsafe { core::ptr::read_volatile(rec.preempt_info.get()) }
}

macro_rules! one_instruction_rmw {
    ($name:ident, $op:literal) => {
        #[inline(always)]
        fn $name(value: u32) {
            let Some(rec) = vcpu::try_vrec() else {
                return;
            };
            // SAFETY: one aligned read-modify-write of this vCPU's own word.
            unsafe {
                asm!(
                    concat!($op, " dword ptr [{p} + {off}], {v:e}"),
                    p = in(reg) rec,
                    off = const core::mem::offset_of!(VcpuRec, preempt_info),
                    v = in(reg) value,
                    options(nostack),
                );
            }
        }
    };
}

one_instruction_rmw!(add_assign, "add");
one_instruction_rmw!(bitand_assign, "and");
one_instruction_rmw!(bitor_assign, "or");

/// Read both local words from the same running vCPU.
#[inline]
pub(crate) fn atomic_state() -> (u32, bool) {
    let Some(rec) = vcpu::try_vrec() else {
        return (0, false);
    };
    // SAFETY: the carrier owns the aligned counter. IRQ delivery can
    // change the reschedule bit but leaves the guard count unchanged.
    let state = unsafe { rec.preempt_info.get().read_volatile() };
    (state & GUARD_COUNT_MASK, irq::state(rec) != 0)
}

/// Whether this vCPU's virtual interrupts are masked for any reason.
#[inline(always)]
pub(crate) fn irq_is_off() -> bool {
    vcpu::try_vrec().is_some_and(|rec| irq::state(rec) != 0)
}

pub(crate) fn has_irq_guard() -> bool {
    vcpu::try_vrec().is_some_and(|rec| irq::state(rec) & GUARD_COUNT_MASK != 0)
}

/// Clears only the explicit bit, without recursively dispatching interrupts.
#[inline(always)]
pub(crate) fn unmask_without_delivery() {
    if let Some(rec) = vcpu::try_vrec() {
        irq::keep_bits(rec, GUARD_COUNT_MASK);
    }
}

/// Checks the state left by the last user-entry hook, including in release builds.
#[inline(always)]
pub(crate) fn assert_user_entry() {
    let rec = vcpu::vrec();
    // SAFETY: this vCPU owns the counter. A reschedule request may stay pending.
    let state = unsafe { rec.preempt_info.get().read_volatile() };
    assert!(state & GUARD_COUNT_MASK == 0 && irq::state(rec) == 1);
}

/// Takes a guard and reports whether it masked an enabled vCPU.
#[inline]
pub(crate) fn inc_irq_guard_count(rec: &VcpuRec) -> bool {
    // Never let a forgotten guard carry into the explicit mask bit.
    // A nonzero count already excludes intervening upcalls.
    if irq::state(rec) & GUARD_COUNT_MASK == GUARD_COUNT_MASK {
        // Both the panic handler and a poweroff callback may take another guard.
        core::hint::cold_path();
        crate::power::stop(crate::power::ExitCode::Failure);
    }
    irq::increment(rec) == 0
}

#[inline]
pub(crate) fn dec_irq_guard_count() {
    // A scheduler handoff can transfer a guard. Resolve the current
    // record again on release instead of saving a pointer in the guard.
    let Some(rec) = vcpu::try_vrec() else {
        return;
    };
    let state = irq::state(rec);
    debug_assert_ne!(state & GUARD_COUNT_MASK, 0);
    if state != 1 {
        irq::subtract(rec, 1);
        return;
    }

    release_last_irq_guard(rec);
}

/// Consumes the guard held across a normal syscall return.
///
/// # Safety
///
/// The caller must pass the sole guard checked by `assert_user_entry`.
/// No callbacks, guest switches or IRQ mask changes may intervene.
#[inline(always)]
pub(crate) unsafe fn consume_user_irq_guard(guard: crate::irq::DisabledLocalIrqGuard) {
    let rec = vcpu::vrec();
    debug_assert_eq!(irq::state(rec), 1);
    core::mem::forget(guard);
    release_last_irq_guard(rec);
}

#[inline(always)]
fn release_last_irq_guard(rec: &VcpuRec) {
    // Release the last guard before polling. An upcall that wins this
    // race drains the same pending bits and resumes the interrupted task.
    irq::replace(rec, 0);
    if rec.pending.load(Ordering::Relaxed) != 0 {
        core::hint::cold_path();
        irq::set_bits(rec, IRQ_EXPLICIT);
        // An intervening upcall may have left a guard on this vCPU.
        // Check its depth while masked so new events stay pending.
        if irq::state(rec) & GUARD_COUNT_MASK == 0 {
            vcpu::deliver_no_switch();
        }
        irq::keep_bits(rec, GUARD_COUNT_MASK);
    }
}

/// Returns whether the current task _should_ be preempted or not.
pub(crate) fn should_preempt() -> bool {
    load() == 0 && !irq_is_off()
}

pub(crate) fn need_preempt() -> bool {
    load() & NEED_PREEMPT_MASK == 0
}

pub(crate) fn set_need_preempt() {
    bitand_assign(!NEED_PREEMPT_MASK);
}

pub(crate) fn clear_need_preempt() {
    bitor_assign(NEED_PREEMPT_MASK);
}

pub(crate) fn get_guard_count() -> u32 {
    load() & GUARD_COUNT_MASK
}

/// Takes a preemption guard.
#[inline(always)]
pub(crate) fn inc_guard_count() {
    add_assign(1);
}

/// Dropping a guard leaves any reschedule request for the next guest
/// scheduling point. Interrupt delivery does not depend on this count.
#[inline(always)]
pub(crate) fn dec_guard_count() {
    debug_assert!(get_guard_count() > 0);
    let Some(rec) = vcpu::try_vrec() else {
        return;
    };
    // SAFETY: The local vCPU owns this word. The single subtraction
    // preserves bit 31 even if a handler requests a task switch.
    unsafe {
        asm!(
            "sub dword ptr [{word}], 1",
            word = in(reg) rec.preempt_info.get(),
            options(nostack),
        );
    }
    // SAFETY: A local handler can change bit 31. Only guard depth matters.
    if unsafe { core::ptr::read_volatile(rec.preempt_info.get()) } & GUARD_COUNT_MASK == 0 {
        vcpu::return_slice(rec, crate::abi::GrantKind::Guard);
    }
}

/// Transfers a counted mask to the dispatcher, preserving other guards.
/// The explicit bit prevents the drop from draining pending events.
pub(crate) fn mask_for_dispatch(guard: crate::irq::DisabledLocalIrqGuard) {
    irq_mask();
    drop(guard);
}

/// Sets the explicit mask independently of any guards.
#[inline(always)]
pub(crate) fn irq_mask() {
    if let Some(rec) = vcpu::try_vrec() {
        irq::set_bits(rec, IRQ_EXPLICIT);
    }
}

/// Masks only the local copy or dispatch operation. Restoring the flag
/// must not recursively dispatch from within the dispatcher or scheduler.
#[inline(always)]
pub(crate) fn with_irqs_masked<R>(operation_fn: impl FnOnce() -> R) -> R {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            unmask_without_delivery();
        }
    }

    if irq_is_off() {
        return operation_fn();
    }
    irq_mask();
    let _restore = Restore;
    operation_fn()
}
