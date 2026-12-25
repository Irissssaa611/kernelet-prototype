// SPDX-License-Identifier: MPL-2.0
//! Raw TypedIO service boundary. Safe drivers use the `typed_io` crate.

/// Calls the instance's TypedIO service synchronously.
///
/// # Safety
/// The caller must obey the shared TypedIO operation ABI, retaining all pointer
/// arguments for the call and all lent untyped frames until their return records.
/// Output storage must be exclusively writable; input storage must be initialized.
/// OPEN_QUEUE and SUBMIT require virtual interrupts enabled and no spin locks.
pub unsafe fn service(op: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> i64 {
    if op == 2 || op == 4 {
        crate::sync::r2::assert_no_spin_lock("typed_io");
        crate::sync::r2::assert_irqs_enabled("typed_io");
    }
    // SAFETY: The caller supplies the operation-specific ownership guarantees.
    unsafe { (crate::abi::svc().typed_io)(op, a0, a1, a2, a3) }
}
