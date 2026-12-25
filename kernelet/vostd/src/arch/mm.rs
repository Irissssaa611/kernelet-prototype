// SPDX-License-Identifier: MPL-2.0

//! The paging system of x86-64, and what this virtual CPU has activated.

use core::sync::atomic::Ordering;

use crate::{
    abi::{self, AccessResult, KLET_ACCESS_OK, UserAccessOp},
    arch::cpu::context::PageFaultErrorCode,
    mm::{PagingConstsTrait, PagingLevel, fault},
    task::preempt::cpu_local::with_irqs_masked,
    vcpu,
};

/// The constants of the 4-level x86-64 paging system.
#[derive(Clone, Debug)]
pub(crate) struct PagingConsts {}

impl PagingConstsTrait for PagingConsts {
    const BASE_PAGE_SIZE: usize = 4096;
    const NR_LEVELS: PagingLevel = 4;
    const HIGHEST_TRANSLATION_LEVEL: PagingLevel = 1;
    const PTE_SIZE: usize = 8;
    const ADDRESS_WIDTH: usize = 48;
    const VA_SIGN_EXT: bool = true;
}

pub(crate) fn is_current_space(id: u64) -> bool {
    // Callers retain the backend, so the id cannot be reused here.
    vcpu::try_vrec().map_or(0, |rec| rec.space.load(Ordering::Relaxed)) == id
}

/// Copies or fills bytes, resuming from the faulting offset after handled faults.
///
/// Each `user_access` call processes at most `USER_ACCESS_CHUNK` bytes so long
/// transfers return to guest text promptly for eviction and preemption checks.
/// `REP MOVSB` and `REP STOSB` leave the unprocessed byte count in `RCX` on a
/// fault, allowing the loop to resume at the failing byte once resolved.
fn transfer(
    dst: usize,
    src: usize,
    len: usize,
    access_fn: impl Fn(usize, usize) -> AccessResult,
) -> usize {
    const USER_ACCESS_CHUNK: usize = 64 * 1024;

    let mut left = len;
    while left != 0 {
        let offset = len - left;
        let chunk = left.min(USER_ACCESS_CHUNK);
        let result = with_irqs_masked(|| access_fn(offset, chunk));
        let done = chunk - result.value;
        left -= done;
        if result.error_code == KLET_ACCESS_OK {
            debug_assert_eq!(result.value, 0);
            continue;
        }
        let flags = PageFaultErrorCode::from_bits_truncate(result.error_code);
        let base = if flags.contains(PageFaultErrorCode::WRITE) {
            dst
        } else {
            src
        };
        if !fault::handle(base + offset + done, flags) {
            return left;
        }
    }
    0
}

/// # Safety
/// Both ranges must be valid for their access or lie in user space.
pub(crate) unsafe fn __memcpy_fallible(dst: *mut u8, src: *const u8, len: usize) -> usize {
    transfer(dst.addr(), src.addr(), len, |offset, left| {
        let op = UserAccessOp::Copy(src.wrapping_add(offset));
        // SAFETY: Both suffixes are within the ranges guaranteed by the caller.
        unsafe { (abi::svc().user_access)(dst.wrapping_add(offset), left, op) }
    })
}

/// # Safety
/// The destination must be writable or lie in user space.
pub(crate) unsafe fn __memset_fallible(dst: *mut u8, value: u8, len: usize) -> usize {
    transfer(dst.addr(), dst.addr(), len, |offset, left| {
        // SAFETY: The suffix is within the range guaranteed by the caller.
        unsafe {
            (abi::svc().user_access)(dst.wrapping_add(offset), left, UserAccessOp::Set(value))
        }
    })
}

/// # Safety
/// `op` must be an atomic operation on an aligned word valid for that access or in user space.
unsafe fn atomic(ptr: *mut u32, op: UserAccessOp) -> u64 {
    loop {
        // SAFETY: The caller guarantees one aligned word. A fault commits no write.
        let result = with_irqs_masked(|| unsafe {
            (abi::svc().user_access)(ptr.cast(), size_of::<u32>(), op)
        });
        if result.error_code == KLET_ACCESS_OK {
            return result.value as u64;
        }
        if !fault::handle(
            ptr.addr(),
            PageFaultErrorCode::from_bits_truncate(result.error_code),
        ) {
            return u64::MAX;
        }
    }
}

/// # Safety
/// `ptr` must be aligned for `u32`. The word must be readable or in user space.
pub(crate) unsafe fn __atomic_load_fallible(ptr: *const u32) -> u64 {
    // SAFETY: The host only reads the aligned word guaranteed by the caller.
    unsafe { atomic(ptr.cast_mut(), UserAccessOp::AtomicLoad) }
}

/// # Safety
/// `ptr` must be aligned for `u32`. The word must be writable or in user space.
pub(crate) unsafe fn __atomic_cmpxchg_fallible(ptr: *mut u32, old: u32, new: u32) -> u64 {
    // SAFETY: The caller guarantees an aligned word for compare-exchange.
    unsafe { atomic(ptr, UserAccessOp::AtomicCmpxchg { old, new }) }
}
