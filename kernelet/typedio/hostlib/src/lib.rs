// SPDX-License-Identifier: MPL-2.0

//! Module entry points and allocator; C owns one Arc count for each instance.

#![no_std]
#![feature(alloc_error_handler, allocator_ext)]
extern crate alloc;
mod vsock;
use alloc::sync::Arc;
use core::{cell::UnsafeCell, mem::ManuallyDrop};

use typed_io::{
    abi,
    host::{self, Instance, Registry},
};

#[global_allocator]
static ALLOCATOR: host::KernelAllocator = host::KernelAllocator;
#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    host::panic()
}

fn errno_result<T>(result: Result<T, i32>, value_fn: impl FnOnce(T) -> i64) -> i64 {
    result.map_or_else(|error| -i64::from(error), value_fn)
}

#[alloc_error_handler]
fn allocation_error(_: core::alloc::Layout) -> ! {
    host::panic()
}

struct Global(UnsafeCell<Option<Registry>>);
// SAFETY: Initialized at module init, immutable until module exit after all users end.
unsafe impl Sync for Global {}
static REGISTRY: Global = Global(UnsafeCell::new(None));
/// # Safety
/// Called once by module initialization, before any other TypedIO entry point.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_init() -> i32 {
    let result = (|| {
        let mut registry = Registry::new()?;
        registry.register(abi::DEVICE_VSOCK, vsock::factory)?;
        registry.register(
            abi::DEVICE_BLOCK,
            typed_io_backends::block::BlockBackend::attachment,
        )?;
        registry.register(
            abi::DEVICE_RAMDISK,
            typed_io_backends::ramdisk::RamDisk::attachment,
        )?;
        // SAFETY: Module initialization precedes every router user.
        unsafe { vsock::init()? };
        // SAFETY: Called once during module init, before publication.
        unsafe { *REGISTRY.0.get() = Some(registry) };
        Ok::<_, i32>(())
    })();
    result.map_or_else(|e| -e, |()| 0)
}

/// # Safety
/// Called only during module exit, after all registry users have ended.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_exit() {
    // SAFETY: Module exit runs only after all external references and workers end.
    unsafe { *REGISTRY.0.get() = None };
    // SAFETY: C has stopped all carriers, socket users and workers.
    unsafe { vsock::exit() };
}

/// # Safety
/// inst stays valid until tio_detach returns, after all service calls have stopped.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_instance_new(inst: usize) -> usize {
    // SAFETY: The C caller satisfies Instance::new's lifetime contract.
    unsafe { Instance::new(inst) }
        .map(|v| Arc::into_raw(v) as usize)
        .unwrap_or(0)
}

/// Borrows the strong count retained by C without changing its reference count.
/// # Safety
/// `handle` must be a live result of `tio_instance_new`; C's strong count must
/// remain retained until the returned borrow is no longer used. Never extract
/// or drop the inner Arc, and never race this borrow with `tio_detach`.
unsafe fn borrow_instance(handle: usize) -> ManuallyDrop<Arc<Instance>> {
    // SAFETY: The caller retains C's count; ManuallyDrop prevents releasing it.
    ManuallyDrop::new(unsafe { Arc::from_raw(handle as *const Instance) })
}

/// # Safety
/// handle is a live instance, serialized against detach by C lifecycle rules.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_attach(handle: usize, kind: u32, flags: u32, argument: u64) -> i64 {
    // SAFETY: Module initialization precedes attachments; C retains handle.
    let (registry, instance) = unsafe { ((&*REGISTRY.0.get()).as_ref(), borrow_instance(handle)) };
    errno_result(
        registry
            .ok_or(abi::ENODEV)
            .and_then(|r| r.attach(&instance, kind, flags, argument)),
        i64::from,
    )
}

/// # Safety
/// Called exactly once after carriers stop; consumes C's instance reference.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_detach(handle: usize) {
    // SAFETY: Ownership of C's original strong count is transferred here.
    let instance = unsafe { Arc::from_raw(handle as *const Instance) };
    instance.detach();
}

/// # Safety
/// handle is live and C teardown cannot run concurrently with a service.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_service(
    handle: usize,
    vcpu: u32,
    op: u64,
    a0: u64,
    a1: u64,
    a2: u64,
    a3: u64,
) -> i64 {
    if handle == 0 {
        return -(abi::ENOENT as i64);
    }
    // SAFETY: C holds the instance for this service's entire duration.
    unsafe { borrow_instance(handle) }.service(vcpu, op, [a0, a1, a2, a3])
}
