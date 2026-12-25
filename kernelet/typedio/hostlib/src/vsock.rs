// SPDX-License-Identifier: MPL-2.0
//! Trusted C file adapter boundary. C retains a live socket ID until release.
use alloc::sync::Arc;
use core::cell::UnsafeCell;

use typed_io::{
    abi::*,
    host::{Attachment, pipe::Notifier},
};
use typed_io_backends::vsock::Router;
use typed_io_protocols::vsock::*;

struct Global(UnsafeCell<Option<Arc<Router>>>);
// SAFETY: Initialized before publication; removed only when module users are gone.
unsafe impl Sync for Global {}
static ROUTER: Global = Global(UnsafeCell::new(None));
pub(super) fn init() -> Result<(), i32> {
    let router = Router::new()?;
    // SAFETY: Module init is single-threaded and precedes publication.
    unsafe { *ROUTER.0.get() = Some(router) };
    Ok(())
}
pub(super) fn exit() {
    // SAFETY: Module teardown excludes all socket/attachment operations.
    unsafe { *ROUTER.0.get() = None };
}
fn router() -> &'static Arc<Router> {
    // SAFETY: Every entry point runs between module initialization and exit.
    unsafe {
        (&*ROUTER.0.get())
            .as_ref()
            .expect("initialized Vsock router")
    }
}
pub(super) fn factory(id: u32, flags: u32, cid: u64) -> Result<Attachment, i32> {
    if flags != 0 {
        return Err(EINVAL);
    }
    router().attachment(
        id,
        VsockConfig::new(u32::try_from(cid).map_err(|_| EINVAL)?),
    )
}
unsafe extern "C" {
    fn tio_c_vsock_wake(wait: usize);
    fn tio_c_vsock_wait_put(wait: usize);
    fn tio_c_vsock_wait_get(wait: usize);
}
struct Wake(usize);
impl Notifier for Wake {
    fn notify(&self) {
        // SAFETY: This notifier retains the C wait record, and wake is IRQ-safe.
        unsafe { tio_c_vsock_wake(self.0) };
    }
}
impl Drop for Wake {
    fn drop(&mut self) {
        // SAFETY: Releases the reference acquired by notifier().
        unsafe { tio_c_vsock_wait_put(self.0) };
    }
}
unsafe fn notifier(wait: usize) -> Result<Arc<dyn Notifier>, i32> {
    // SAFETY: C keeps a reference across this call.
    unsafe { tio_c_vsock_wait_get(wait) };
    Arc::try_new(Wake(wait))
        .map(|w| w as Arc<dyn Notifier>)
        .map_err(|_| ENOMEM)
}
fn status(r: Result<(), i32>) -> i64 {
    r.map_or_else(|e| -(e as i64), |()| 0)
}
/// # Safety
/// wait is a live C wait record retained across this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_open(wait: usize) -> i64 {
    // SAFETY: Caller retains the supplied wait record.
    unsafe { notifier(wait) }
        .and_then(|w| router().open(w))
        .map_or_else(|e| -(e as i64), |id| id as i64)
}
#[unsafe(no_mangle)]
pub extern "C" fn tio_vsock_close(id: u64) {
    router().close(id);
}
#[unsafe(no_mangle)]
pub extern "C" fn tio_vsock_bind(id: u64, port: u32) -> i64 {
    status(router().bind(id, port))
}
#[unsafe(no_mangle)]
pub extern "C" fn tio_vsock_listen(id: u64, backlog: u32) -> i64 {
    status(router().listen(id, backlog))
}
#[unsafe(no_mangle)]
pub extern "C" fn tio_vsock_connect(id: u64, cid: u32, port: u32) -> i64 {
    status(router().connect(
        id,
        Address {
            cid: ContextId(cid),
            port: Port(port),
        },
    ))
}
#[unsafe(no_mangle)]
pub extern "C" fn tio_vsock_status(id: u64) -> i64 {
    status(router().status(id))
}
#[unsafe(no_mangle)]
pub extern "C" fn tio_vsock_shutdown(id: u64, how: u32) -> i64 {
    status(match how {
        0 => router().shutdown(id, ShutdownDirection::Receive),
        1 => router().shutdown(id, ShutdownDirection::Send),
        2 => router().shutdown(id, ShutdownDirection::Both),
        _ => Err(EINVAL),
    })
}
/// # Safety
/// cid and port point to writable u32 outputs; wait is a retained C wait record.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_accept(
    id: u64,
    wait: usize,
    cid: *mut u32,
    port: *mut u32,
) -> i64 {
    // SAFETY: The C adapter owns all three pointers throughout this call.
    let result = unsafe { notifier(wait) }.and_then(|w| router().accept(id, w));
    match result {
        Ok((id, peer)) => {
            // SAFETY: C supplies live, aligned output fields.
            unsafe {
                *cid = peer.cid.0;
                *port = peer.port.0;
            }
            id as i64
        }
        Err(e) => -(e as i64),
    }
}
/// # Safety
/// cid and port point to writable u32 outputs.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_name(id: u64, peer: bool, cid: *mut u32, port: *mut u32) -> i64 {
    match router().name(id, peer) {
        Ok(a) => {
            // SAFETY: C supplies live, aligned output fields.
            unsafe {
                *cid = a.cid.0;
                *port = a.port.0;
            }
            0
        }
        Err(e) => -(e as i64),
    }
}
#[unsafe(no_mangle)]
pub extern "C" fn tio_vsock_io(id: u64, user: u64, len: usize, write: bool) -> i64 {
    router()
        .connected(id)
        .and_then(|c| {
            if write {
                c.write(user, len)
            } else {
                c.read(user, len)
            }
        })
        .map_or_else(|e| -(e as i64), |n| n as i64)
}
#[unsafe(no_mangle)]
pub extern "C" fn tio_vsock_request(id: u64, len: usize, write: bool) -> i64 {
    status(router().connected(id).and_then(|c| c.request(len, write)))
}
#[unsafe(no_mangle)]
pub extern "C" fn tio_vsock_poll(id: u64) -> u32 {
    router().poll(id)
}

#[unsafe(no_mangle)]
pub extern "C" fn tio_vsock_abort(id: u64) {
    if let Ok(c) = router().connected(id) {
        c.reset();
    }
}
