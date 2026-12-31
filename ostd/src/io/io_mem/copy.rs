// SPDX-License-Identifier: MPL-2.0

//! Copies between device memory and regular memory.

use crate::{
    arch::io::io_mem::{
        copy_from_mmio, copy_from_mmio_fallible, copy_to_mmio, copy_to_mmio_fallible, memset_mmio,
    },
    mm::{
        Fallible, Infallible,
        io::copy::{Memcpy, Memset},
    },
};

/// A marker type for I/O memory regions.
///
/// This marker is used by `memcpy` and `memset`
/// to indicate that a source or destination operand
/// resides in I/O memory (MMIO).
///
/// Unlike [`Fallible`] and [`Infallible`],
/// `Io` cannot statically determine
/// whether a memory access will fault:
/// MMIO fallibility is platform-dependent.
/// For example, on Intel TDX
/// every MMIO access triggers a #VE exception,
/// whereas on a non-CVM x86 host
/// the same access completes without faulting.
pub(super) enum Io {}

// SAFETY: Delegates to `copy_from_mmio`, which correctly copies from MMIO
// to kernel memory using MMIO-safe load/store operations.
unsafe impl Memcpy<Io> for Infallible {
    type Result = ();

    unsafe fn memcpy(dst: *mut u8, src: *const u8, len: usize) {
        // SAFETY: The safety is upheld by the caller.
        unsafe { copy_from_mmio(dst, src, len) };
    }
}

// SAFETY: Delegates to `copy_from_mmio_fallible`,
// which preserves fallible semantics and handles CVM/non-CVM differences.
unsafe impl Memcpy<Io> for Fallible {
    type Result = usize;

    unsafe fn memcpy(dst: *mut u8, src: *const u8, len: usize) -> usize {
        // SAFETY: The safety is upheld by the caller.
        unsafe { copy_from_mmio_fallible(dst, src, len) }
    }
}

// SAFETY: Delegates to `copy_to_mmio`, which copies from kernel memory
// to MMIO using MMIO-safe load/store operations.
unsafe impl Memcpy<Infallible> for Io {
    type Result = ();

    unsafe fn memcpy(dst: *mut u8, src: *const u8, len: usize) {
        // SAFETY: The safety is upheld by the caller.
        unsafe { copy_to_mmio(src, dst, len) };
    }
}

// SAFETY: Delegates to `copy_to_mmio_fallible`,
// which preserves fallible semantics and handles CVM/non-CVM differences.
unsafe impl Memcpy<Fallible> for Io {
    type Result = usize;

    unsafe fn memcpy(dst: *mut u8, src: *const u8, len: usize) -> usize {
        // SAFETY: The safety is upheld by the caller.
        unsafe { copy_to_mmio_fallible(src, dst, len) }
    }
}

// SAFETY: Delegates to architecture MMIO fill entry,
// which uses MMIO-safe stores on CVM guests and optimized string ops otherwise.
unsafe impl Memset for Io {
    type Result = ();

    unsafe fn memset(dst: *mut u8, value: u8, len: usize) {
        // SAFETY: The safety is upheld by the caller.
        unsafe { memset_mmio(dst, value, len) };
    }
}
