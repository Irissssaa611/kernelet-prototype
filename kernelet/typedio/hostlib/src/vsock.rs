// SPDX-License-Identifier: MPL-2.0

//! Trusted C file adapter boundary. C retains a live socket ID until release.

use alloc::sync::Arc;
use core::cell::UnsafeCell;

use typed_io::{
    abi::*,
    host::{Attachment, pipe::Notifier},
};
use typed_io_backends::vsock::{Connected, Router};
use typed_io_protocols::vsock::*;

// Linux shutdown(2) values.
const SHUT_RD: u32 = 0;
const SHUT_WR: u32 = 1;
const SHUT_RDWR: u32 = 2;

// Mirrors enum tio_vsock_direction and enum tio_vsock_address in typedio_ffi.h.
#[repr(u32)]
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum IoDirection {
    Read,
    Write,
}

#[repr(u32)]
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum AddressKind {
    Local,
    Peer,
}

impl TryFrom<u32> for IoDirection {
    type Error = i32;
    fn try_from(value: u32) -> Result<Self, i32> {
        match value {
            0 => Ok(Self::Read),
            1 => Ok(Self::Write),
            _ => Err(EINVAL),
        }
    }
}

impl TryFrom<u32> for AddressKind {
    type Error = i32;
    fn try_from(value: u32) -> Result<Self, i32> {
        match value {
            0 => Ok(Self::Local),
            1 => Ok(Self::Peer),
            _ => Err(EINVAL),
        }
    }
}

struct Global(UnsafeCell<Option<Arc<Router>>>);
// SAFETY: Initialized before publication; removed only when module users are gone.
unsafe impl Sync for Global {}
static ROUTER: Global = Global(UnsafeCell::new(None));
/// # Safety
/// Run once before any router access, with no concurrent readers.
pub(super) unsafe fn init() -> Result<(), i32> {
    let router = Router::new()?;
    // SAFETY: Module init is single-threaded and precedes publication.
    unsafe { *ROUTER.0.get() = Some(router) };
    Ok(())
}

/// # Safety
/// All router users and borrowed references must have ended; none may start.
pub(super) unsafe fn exit() {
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

mod wake {
    use super::*;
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

    /// # Safety
    /// `wait` is a live C wait record retained by the caller throughout this call.
    pub(super) unsafe fn notifier(wait: usize) -> Result<Arc<dyn Notifier>, i32> {
        // SAFETY: C keeps a reference across this call.
        unsafe { tio_c_vsock_wait_get(wait) };
        Arc::try_new(Wake(wait))
            .map(|w| w as Arc<dyn Notifier>)
            .map_err(|_| ENOMEM)
    }
}

use wake::notifier;

fn status(r: Result<(), i32>) -> i64 {
    super::errno_result(r, |()| 0)
}

/// # Safety
/// wait is a live C wait record retained across this call.
/// Call only after successful `tio_init` and before `tio_exit`; teardown must
/// not race this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_open(wait: usize) -> i64 {
    // SAFETY: Caller retains the supplied wait record.
    super::errno_result(
        unsafe { notifier(wait) }.and_then(|w| router().open(w)),
        |id| id as i64,
    )
}

/// # Safety
/// Call only after successful `tio_init` and before `tio_exit`; teardown must
/// not race this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_close(id: u64) {
    router().close(id);
}

/// # Safety
/// Call only after successful `tio_init` and before `tio_exit`; teardown must
/// not race this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_bind(id: u64, port: u32) -> i64 {
    status(router().bind(id, port))
}

/// # Safety
/// Call only after successful `tio_init` and before `tio_exit`; teardown must
/// not race this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_listen(id: u64, backlog: u32) -> i64 {
    status(router().listen(id, backlog))
}

/// # Safety
/// Call only after successful `tio_init` and before `tio_exit`; teardown must
/// not race this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_connect(id: u64, cid: u32, port: u32) -> i64 {
    status(router().connect(
        id,
        Address {
            cid: ContextId(cid),
            port: Port(port),
        },
    ))
}

/// # Safety
/// Call only after successful `tio_init` and before `tio_exit`; teardown must
/// not race this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_status(id: u64) -> i64 {
    status(router().status(id))
}

/// # Safety
/// Call only after successful `tio_init` and before `tio_exit`; teardown must
/// not race this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_shutdown(id: u64, how: u32) -> i64 {
    status(match how {
        SHUT_RD => router().shutdown(id, ShutdownDirection::Receive),
        SHUT_WR => router().shutdown(id, ShutdownDirection::Send),
        SHUT_RDWR => router().shutdown(id, ShutdownDirection::Both),
        _ => Err(EINVAL),
    })
}

/// # Safety
/// cid and port point to writable u32 outputs; wait is a retained C wait record.
/// Call only after successful `tio_init` and before `tio_exit`; teardown must
/// not race this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_accept(
    id: u64,
    wait: usize,
    cid: *mut u32,
    port: *mut u32,
) -> i64 {
    // SAFETY: The C adapter owns all three pointers throughout this call.
    let result = unsafe { notifier(wait) }.and_then(|w| router().accept(id, w));
    super::errno_result(result, |(id, peer)| {
        // SAFETY: C supplies live, aligned output fields.
        unsafe {
            *cid = peer.cid.0;
            *port = peer.port.0;
        }
        id as i64
    })
}

/// # Safety
/// cid and port point to writable u32 outputs.
/// Call only after successful `tio_init` and before `tio_exit`; teardown must
/// not race this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_name(id: u64, kind: u32, cid: *mut u32, port: *mut u32) -> i64 {
    let kind = match AddressKind::try_from(kind) {
        Ok(kind) => kind,
        Err(error) => return -i64::from(error),
    };
    let address = match kind {
        AddressKind::Peer => router().peer_address(id),
        AddressKind::Local => router().local_address(id),
    };
    super::errno_result(address, |address| {
        // SAFETY: C supplies live, aligned output fields.
        unsafe {
            *cid = address.cid.0;
            *port = address.port.0;
        }
        0
    })
}

/// Acquires a file-owned strong connection reference during cold setup.
/// # Safety
/// `out` is writable; the socket is live between module init and exit.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_connection(id: u64, out: *mut *const Connected) -> i64 {
    super::errno_result(router().connected(id), |connection| {
        // SAFETY: C supplies its private pointer output.
        unsafe { *out = Arc::into_raw(connection) };
        0
    })
}

/// # Safety
/// `connection` is one reference from `tio_vsock_connection`, no longer borrowed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_connection_put(connection: *const Connected) {
    // SAFETY: Consumes exactly the strong reference transferred to C.
    drop(unsafe { Arc::from_raw(connection) });
}

/// # Safety
/// `connection` is retained by the calling file throughout this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_io(
    connection: *const Connected,
    user: u64,
    len: usize,
    direction: u32,
) -> i64 {
    let direction = match IoDirection::try_from(direction) {
        Ok(direction) => direction,
        Err(error) => return -i64::from(error),
    };
    // SAFETY: The file keeps its connection reference until final release.
    let connection = unsafe { &*connection };
    super::errno_result(
        match direction {
            IoDirection::Write => connection.write(user, len),
            IoDirection::Read => connection.read(user, len),
        },
        |bytes| bytes as i64,
    )
}

/// # Safety
/// `connection` is retained by the calling file throughout this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_request(
    connection: *const Connected,
    len: usize,
    direction: u32,
) -> i64 {
    let direction = match IoDirection::try_from(direction) {
        Ok(direction) => direction,
        Err(error) => return -i64::from(error),
    };
    // SAFETY: The file keeps its connection reference until final release.
    status(unsafe { &*connection }.request(len, direction == IoDirection::Write))
}

/// # Safety
/// `connection` is retained by the calling file throughout this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_connected_poll(connection: *const Connected) -> u32 {
    // SAFETY: The file keeps its connection reference until final release.
    unsafe { &*connection }.poll()
}

/// # Safety
/// Call between module init and exit, with a live unconnected/listening socket.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_poll(id: u64) -> u32 {
    router().poll(id)
}

/// # Safety
/// `connection` is retained by the calling file throughout this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn tio_vsock_abort(connection: *const Connected) {
    // SAFETY: The file keeps its connection reference until final release.
    unsafe { &*connection }.reset();
}
