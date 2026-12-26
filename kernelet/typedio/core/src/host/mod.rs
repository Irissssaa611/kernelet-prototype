// SPDX-License-Identifier: MPL-2.0

//! Trusted host transport. Backends implement device policy using owned requests.
//!
//! [`Registry`] creates [`Attachment`]s through factories. Each [`Instance`]
//! dispatches services to queues and pipe endpoints. Queue admission produces
//! [`AcceptedRequest`]s; [`Completer`] publishes their replies and [`KletBuf`]
//! retains granted pages. [`Producer`], [`Consumer`] and [`PipeControl`] provide
//! byte streams. [`block_target`] owns Linux file I/O; private `sys` adapters and
//! [`SpinLock`]/[`Mutex`] isolate Linux memory and synchronization contracts.

pub mod block_target;
mod buffer;
pub mod pipe;
mod queue;
mod registry;
mod sync;
mod sys;
use alloc::boxed::Box;
use core::{
    alloc::{GlobalAlloc, Layout},
    ffi::c_void,
};

pub use buffer::KletBuf;
pub use pipe::{Consumer, Notifier, PipeControl, Producer, create_pipe};
pub use queue::{AcceptedRequest, Completer, DecodeCx, EncodeCx};
pub use registry::{Attachment, Backend, Caller, Factory, Instance, Registry};
pub use sync::{Mutex, SpinLock};

use crate::abi::ENOMEM;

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
pub fn defer<F: FnOnce() + Send + 'static>(run_fn: F) -> Result<(), i32> {
    /// # Safety
    /// `ptr` transfers a live Box<F>, exactly once, with these type parameters.
    unsafe extern "C" fn invoke<F: FnOnce()>(ptr: *mut c_void) {
        // SAFETY: Successful enqueue transfers this unique Box to exactly one invocation.
        let run_fn = unsafe { Box::from_raw(ptr.cast::<F>()) };
        run_fn();
    }
    let ptr = Box::into_raw(Box::try_new(run_fn).map_err(|_| ENOMEM)?);
    // SAFETY: C consumes the callback/data only on success.
    if unsafe { sys::tio_c_defer(invoke::<F>, ptr.cast()) } != 0 {
        // SAFETY: Enqueue failed and retained no pointer.
        drop(unsafe { Box::from_raw(ptr) });
        return Err(ENOMEM);
    }
    Ok(())
}

/// Panics the host kernel; never returns.
pub fn panic() -> ! {
    // SAFETY: The shim takes no arguments and panics the host. Keep an explicit
    // terminal instruction so objtool sees the end before the C shim is linked.
    unsafe {
        sys::tio_c_panic();
        core::arch::asm!("ud2", options(noreturn, nomem, nostack));
    }
}

/// Reserves fallible host metadata storage without initializing elements.
pub fn try_vec_with_capacity<T>(count: usize) -> Result<alloc::vec::Vec<T>, i32> {
    let mut values = alloc::vec::Vec::new();
    values
        .try_reserve_exact(count)
        .map_err(|_| crate::abi::ENOMEM)?;
    Ok(values)
}

/// Reserves a fallible bounded host FIFO.
pub fn try_deque_with_capacity<T>(count: usize) -> Result<alloc::collections::VecDeque<T>, i32> {
    let mut values = alloc::collections::VecDeque::new();
    values
        .try_reserve_exact(count)
        .map_err(|_| crate::abi::ENOMEM)?;
    Ok(values)
}

fn parse_line(line: u64) -> Result<Option<u32>, i32> {
    match line {
        crate::abi::UNBOUND => Ok(None),
        line if line < crate::abi::IRQ_LINES as u64 => Ok(Some(line as u32)),
        _ => Err(crate::abi::EINVAL),
    }
}

#[cfg(test)]
mod regression;
