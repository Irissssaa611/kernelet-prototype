// SPDX-License-Identifier: MPL-2.0

// OSDK supplies this dispatcher for native kernels. Kernelet images are linked
// directly, so vOSTD dispatches to the same overridable OSTD handler instead.
#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    unsafe extern "Rust" {
        fn __ostd_panic_handler(info: &core::panic::PanicInfo) -> !;
    }
    // SAFETY: the shared panic module supplies a weak default with this signature;
    // `#[ostd::panic_handler]` can replace it with a kernel's own handler.
    unsafe { __ostd_panic_handler(info) }
}
