// SPDX-License-Identifier: MPL-2.0

//! Single-instruction x86 word loads and stores for RAM and device mappings.

use core::arch::asm;

use crate::mm::PodOnce;

/// Reads from a pointer with a non-tearing memory load.
///
/// This function is semantically equivalent to `core::ptr::read_volatile`
/// but is manually implemented with a single memory load instruction.
///
/// # Safety
///
/// The caller must supply a live mapping covering a read of the entire word.
/// The mapping may be concurrently accessed by other CPUs or devices.
///
/// # Guarantee
///
/// The single-memory-load-instruction guarantee is particularly useful for
/// Confidential VMs (CVMs) such as Intel TDX and AMD SEV,
/// where memory loads may cause CPU exceptions (#VE and #VC, respectively)
/// and the kernel has to handle such exceptions
/// by decoding the faulting CPU instruction.
/// As such, the kernel must be compiled to emit simple load/store CPU instructions.
pub(crate) unsafe fn read_once<T: PodOnce>(ptr: *const T) -> T {
    const { assert!(matches!(size_of::<T>(), 1 | 2 | 4 | 8)) };
    assert!(ptr.addr().is_multiple_of(size_of::<T>()));
    let val: u64;

    // SAFETY: The caller guarantees `ptr` is valid for reads.
    unsafe {
        // EFFICIENCY: The match should be optimized out for release builds.
        //
        // This match is resolved at compile-time via monomorphization.
        // Since `size_of::<T>()` is a constant for each concrete instance of this
        // function, the compiler eliminates the branch and only emits the
        // `MOV` instruction for the matching size.
        match size_of::<T>() {
            1 => {
                asm!("mov {0:l}, [{1}]", out(reg) val, in(reg) ptr, options(nostack, readonly, preserves_flags))
            }
            2 => {
                asm!("mov {0:x}, [{1}]", out(reg) val, in(reg) ptr, options(nostack, readonly, preserves_flags))
            }
            4 => {
                asm!("mov {0:e}, [{1}]", out(reg) val, in(reg) ptr, options(nostack, readonly, preserves_flags))
            }
            8 => {
                asm!("mov {0}, [{1}]", out(reg) val, in(reg) ptr, options(nostack, readonly, preserves_flags))
            }
            _ => unreachable!(),
        }
        // EFFICIENCY: This should compile to a no-op for release builds.
        // This is because both the source and destination locations fit in a register.
        // So it only _re-interprets_ bits and no copying is needed.
        core::ptr::read((&val as *const u64).cast::<T>())
    }
}

/// Writes to a pointer with a non-tearing memory store.
///
/// # Safety
///
/// The caller must supply a live mapping covering a write of the entire word.
/// The mapping may be concurrently accessed by other CPUs or devices.
///
/// # Guarantee
///
/// Refer to the "Guarantee" section of [`read_once`].
pub(crate) unsafe fn write_once<T: PodOnce>(ptr: *mut T, val: T) {
    const { assert!(matches!(size_of::<T>(), 1 | 2 | 4 | 8)) };
    assert!(ptr.addr().is_multiple_of(size_of::<T>()));
    let mut tmp: u64 = 0;

    // SAFETY: The caller guarantees `ptr` is valid for writes.
    unsafe {
        // EFFICIENCY: This should be a no-op for release build.
        // This is because both the source and destination locations fit in a register.
        // So it only _re-interprets_ bits and no copying is needed.
        core::ptr::write((&mut tmp as *mut u64).cast::<T>(), val);

        // EFFICIENCY: The match here has no overhead for release build.
        //
        // This match is resolved at compile-time via monomorphization.
        // Since `size_of::<T>()` is a constant for each concrete instance of this
        // function, the compiler eliminates the branch and only emits the
        // `MOV` instruction for the matching size.
        match size_of::<T>() {
            1 => {
                asm!("mov [{0}], {1:l}", in(reg) ptr, in(reg) tmp, options(nostack, preserves_flags))
            }
            2 => {
                asm!("mov [{0}], {1:x}", in(reg) ptr, in(reg) tmp, options(nostack, preserves_flags))
            }
            4 => {
                asm!("mov [{0}], {1:e}", in(reg) ptr, in(reg) tmp, options(nostack, preserves_flags))
            }
            8 => {
                asm!("mov [{0}], {1}", in(reg) ptr, in(reg) tmp, options(nostack, preserves_flags))
            }
            _ => unreachable!(),
        }
    }
}
