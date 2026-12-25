// SPDX-License-Identifier: MPL-2.0

//! Recoverable user-copy faults delivered to the guest memory manager.

use core::sync::atomic::Ordering;

use crate::arch::cpu::context::{CpuException, PageFaultErrorCode, RawPageFaultInfo};

/// Guest memory policy invoked when a kernel copy faults on a guest virtual address.
pub type UserPageFaultHandler = fn(&CpuException) -> Result<(), ()>;
static HANDLER: spin::Once<UserPageFaultHandler> = spin::Once::new();

/// Registers the guest handler once per instance.
pub fn inject_user_page_fault_handler(handler: UserPageFaultHandler) {
    HANDLER.call_once(|| handler);
}

/// Delivers the fault after the host has closed the user access window.
pub(crate) fn handle(addr: usize, error_code: PageFaultErrorCode) -> bool {
    let Some(handler) = HANDLER.get() else {
        return false;
    };
    if let Some(stats) = crate::abi::mem_stats() {
        stats.kernel_faults.fetch_add(1, Ordering::Relaxed);
    }
    handler(&CpuException::PageFault(RawPageFaultInfo {
        addr,
        error_code,
    }))
    .is_ok()
}
