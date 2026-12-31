// SPDX-License-Identifier: MPL-2.0

//! Raw TypedIO service boundary.
//! Safe drivers use the `typed_io` crate.

/// Calls the instance's TypedIO service synchronously.
///
/// # Safety
/// The caller must obey the shared TypedIO operation ABI,
/// retaining all pointer arguments for the call
/// and all lent untyped frames until their return records.
/// Output storage must be exclusively writable; input storage must be initialized.
/// OPEN_QUEUE and SUBMIT require virtual interrupts enabled and no spin locks.
pub unsafe fn service(op: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    if matches!(op, OPEN_QUEUE | SUBMIT) {
        crate::sync::r2::assert_no_spin_lock("typed_io");
        crate::sync::r2::assert_irqs_enabled("typed_io");
    }
    // SAFETY: The caller supplies the operation-specific ownership guarantees.
    unsafe { (crate::abi::svc().typed_io)(op, a0, a1, a2, a3) }
}

/// Resolves a tenant fault returned by the combined pipe copy service.
///
/// # Safety
/// `address` must be the failing address in the active VmSpace and `error_code`
/// must come from that copy's host fault fixup.
/// No reservation may remain active.
pub unsafe fn resolve_copy_fault(address: usize, error_code: u64) -> bool {
    use crate::arch::cpu::context::{CpuException, PageFaultErrorCode, RawPageFaultInfo};

    let Some(handler) = crate::mm::fault::user_page_fault_handler() else {
        return false;
    };
    if let Some(stats) = crate::abi::mem_stats() {
        stats
            .kernel_faults
            .fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    handler(&CpuException::PageFault(RawPageFaultInfo {
        addr: address,
        error_code: PageFaultErrorCode::from_bits_truncate(error_code as usize),
    }))
    .is_ok()
}

include!(concat!(env!("OUT_DIR"), "/typedio_service_constants.rs"));

static TRANSPORT_CLEANUP: spin::Once<fn()> = spin::Once::new();

/// Registers the transport's bounded closed-queue cleanup callback.
pub fn register_cleanup(callback_fn: fn()) {
    TRANSPORT_CLEANUP.call_once(|| callback_fn);
}

pub(crate) fn run_cleanup() {
    if let Some(callback_fn) = TRANSPORT_CLEANUP.get() {
        callback_fn();
    }
}
