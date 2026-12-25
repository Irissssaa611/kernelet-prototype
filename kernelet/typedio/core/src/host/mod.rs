// SPDX-License-Identifier: MPL-2.0
//! Trusted host transport. Backends implement device policy using owned requests.
pub mod block_target;
mod buffer;
pub mod pipe;
mod queue;
mod registry;
mod sync;
#[doc(hidden)]
pub mod sys;
use alloc::boxed::Box;
use core::{
    alloc::{GlobalAlloc, Layout},
    ffi::c_void,
};

pub use buffer::KletBuf;
pub use pipe::{Consumer, PipeControl, Producer};
pub use queue::{AcceptedRequest, Completer, DecodeCx, EncodeCx};
pub use registry::{Attachment, Backend, Caller, Factory, Instance, Registry};
pub use sync::{Mutex, SpinLock};

use crate::TransferError;

/// Kernel allocator. Allocation is process-context only; free is IRQ-safe.
pub struct KernelAllocator;
// SAFETY: C supplies aligned private storage and defers vmalloc frees as needed.
unsafe impl GlobalAlloc for KernelAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: The allocator contract supplies a valid layout.
        unsafe { sys::tio_c_alloc(layout.size(), layout.align()) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, _: Layout) {
        // SAFETY: ptr came from this allocator and has not been freed.
        unsafe { sys::tio_c_free(ptr) }
    }
}
/// Queues a closure on a Linux workqueue, retaining module code until it ends.
/// May allocate and sleep; failure drops the unqueued closure in the caller.
pub fn defer<F: FnOnce() + Send + 'static>(run: F) -> Result<(), TransferError> {
    unsafe extern "C" fn invoke<F: FnOnce()>(ptr: *mut c_void) {
        // SAFETY: Successful enqueue transfers this unique Box to exactly one invocation.
        let run = unsafe { Box::from_raw(ptr.cast::<F>()) };
        run();
    }
    let ptr = Box::into_raw(Box::try_new(run).map_err(|_| TransferError::NoMemory)?);
    // SAFETY: C consumes the callback/data only on success.
    if unsafe { sys::tio_c_defer(invoke::<F>, ptr.cast()) } != 0 {
        // SAFETY: Enqueue failed and retained no pointer.
        drop(unsafe { Box::from_raw(ptr) });
        return Err(TransferError::NoMemory);
    }
    Ok(())
}
pub fn print(message: &str) {
    // SAFETY: The immutable slice remains live throughout the bounded C call.
    unsafe { sys::tio_c_print(message.as_ptr(), message.len()) }
}
