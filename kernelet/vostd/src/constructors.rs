// SPDX-License-Identifier: MPL-2.0

//! Linker-collected component initialization.

/// Calls the image constructors in linker order.
///
/// # Safety
///
/// The bootstrap processor must call this once per initialized image, after the
/// heap is ready. The linker must delimit an aligned array of valid constructors.
pub(crate) unsafe fn invoke() {
    unsafe extern "C" {
        static __sinit_array: u8;
        static __einit_array: u8;
    }
    type Constructor = unsafe extern "C" fn();
    let start = core::ptr::addr_of!(__sinit_array).cast::<Constructor>();
    let end = core::ptr::addr_of!(__einit_array);
    let count = (end.addr() - start.addr()) / size_of::<Constructor>();
    // SAFETY: the linker symbols delimit this image's relocated constructor table.
    for constructor in unsafe { core::slice::from_raw_parts(start, count) } {
        // SAFETY: the caller guarantees the constructors' initialization requirements.
        unsafe { constructor() };
    }
}
