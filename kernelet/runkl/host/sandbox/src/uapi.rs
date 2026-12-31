// SPDX-License-Identifier: MPL-2.0

//! x86-64 ioctl layouts and operations from endovisor/uapi/endovisor.h.

use std::{
    fs::File,
    io::{self, Read},
    mem::size_of,
    os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
};

use super::Key;

/// The interface version shared by the endovisor UAPI and the image ABI.
pub(super) const KLET_VERSION: i32 = include!(concat!(env!("OUT_DIR"), "/klet_version.rs"));

// Request direction and command numbers from endovisor/uapi/endovisor.h.
const NONE: u32 = 0;
const WRITE: u32 = 1;
const READ_WRITE: u32 = 3;
const GET_API_VERSION: u32 = 0x00;
const KIND_REGISTER: u32 = 0x01;
const KIND_LIST: u32 = 0x02;
const KIND_UNREGISTER: u32 = 0x03;
const CREATE: u32 = 0x04;
const REOPEN: u32 = 0x05;
const GET_VCPU_EXEC_FD: u32 = 0x10;
const ATTACH_DEVICE: u32 = 0x11;
const KILL: u32 = 0x15;
const SET_INITRAMFS: u32 = 0x18;
const MANAGE: u32 = 0x19;
const RETIRE: u32 = 0x1a;

const KLET_DEVICE_BLOCK: u32 = 1;
const KLET_DEVICE_VSOCK: u32 = 4;

/// A registered image and its current number of referenced sandboxes.
pub(super) struct Kind {
    pub id: u32,
    pub active: u32,
    pub name: Vec<u8>,
}

/// Register a named kernel image using an open image descriptor.
#[repr(C)]
struct Register {
    image: i32,
    flags: u32,
    name: [u8; 32],
}

/// One kind record returned by the endovisor's enumeration ioctl.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Info {
    id: u32,
    active: u32,
    size: u64,
    name: [u8; 32],
}

/// Enumeration buffer address and capacity, with a count returned by the kernel.
#[repr(C)]
struct List {
    entries: u64,
    capacity: u32,
    count: u32,
}

/// Sandbox creation parameters, including the borrowed kernel command-line buffer.
#[repr(C)]
struct Create {
    kind: u32,
    cpus: u32,
    initial: u64,
    maximum: u64,
    max_tasks: u64,
    cmdline: u64,
    len: u32,
    flags: u32,
}

#[repr(C)]
struct Device {
    kind: u32,
    fd: i32,
    flags: u32,
    value: u32,
}

/// The guest creates mountpoints before applying the OCI read-only policy.
pub(super) fn attach_block(sandbox: &OwnedFd, disk: &File) -> io::Result<()> {
    let mut device = Device {
        kind: KLET_DEVICE_BLOCK,
        fd: disk.as_raw_fd(),
        flags: 0,
        value: 0,
    };
    // SAFETY: Device matches klet_device and disk stays open until the kernel pins it.
    unsafe { call(sandbox.as_raw_fd(), WRITE, ATTACH_DEVICE, &mut device) }.map(drop)
}

/// Attach a unique guest CID before the first carrier starts.
pub(super) fn attach_vsock(sandbox: &OwnedFd, cid: u32) -> io::Result<()> {
    let mut device = Device {
        kind: KLET_DEVICE_VSOCK,
        fd: -1,
        flags: 0,
        value: cid,
    };
    // SAFETY: Device matches klet_device with the vsock_cid union member.
    unsafe { call(sandbox.as_raw_fd(), WRITE, ATTACH_DEVICE, &mut device) }.map(drop)
}

/// Bind the instance key and the proxy's pidfd to the sandbox.
#[repr(C)]
struct Manage {
    key: Key,
    proxy: i32,
    reserved: u32,
}

/// Issues an endovisor ioctl and checks its return value.
///
/// # Safety
///
/// The descriptor must implement the request formed by `direction`, `number`
/// and the size of `T`. The argument must have the matching UAPI layout.
/// Each embedded pointer must remain valid for the kernel's specified access
/// and length until the syscall returns.
unsafe fn call<T>(fd: RawFd, direction: u32, number: u32, arg: &mut T) -> io::Result<i32> {
    let request = ((direction << 30) | ((size_of::<T>() as u32) << 16) | 0xeb00 | number) as _;
    // SAFETY: The caller provides the descriptor, argument layout and buffer lifetimes.
    let result = unsafe { libc::ioctl(fd, request, arg as *mut T) };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

/// Returns the Kernelet interface version reported by the system descriptor.
pub(super) fn version(system: &File) -> io::Result<i32> {
    // SAFETY: GET_API_VERSION takes no argument and returns an integer.
    unsafe { call(system.as_raw_fd(), NONE, GET_API_VERSION, &mut ()) }
}

/// Enumerates the eight kind slots supported by this UAPI.
pub(super) fn kinds(system: &File) -> io::Result<Vec<Kind>> {
    let mut entries = [Info::default(); 8];
    let mut list = List {
        entries: entries.as_mut_ptr() as u64,
        capacity: entries.len() as u32,
        count: 0,
    };
    // SAFETY: List points to capacity contiguous, initialized Info records.
    // Both the array and the list remain writable until enumeration returns.
    unsafe { call(system.as_raw_fd(), READ_WRITE, KIND_LIST, &mut list) }?;
    if list.count as usize > entries.len() {
        return Err(io::Error::other("kind list exceeds supported capacity"));
    }
    Ok(entries[..list.count as usize]
        .iter()
        .map(|e| Kind {
            id: e.id,
            active: e.active,
            name: e.name.split(|c| *c == 0).next().unwrap_or(&[]).to_owned(),
        })
        .collect())
}

/// Registers an open image under a NUL-terminated name and returns its assigned ID.
pub(super) fn register(system: &File, image: &File, name: &[u8]) -> io::Result<u32> {
    let mut req = Register {
        image: image.as_raw_fd(),
        flags: 0,
        name: [0; 32],
    };
    if name.len() >= req.name.len() {
        return Err(io::Error::other("image kind name too long"));
    }
    req.name[..name.len()].copy_from_slice(name);
    // SAFETY: Register is the KIND_REGISTER layout and image remains live.
    Ok(unsafe { call(system.as_raw_fd(), WRITE, KIND_REGISTER, &mut req) }? as u32)
}

/// Removes an unreferenced image registration.
pub(super) fn unregister(system: &File, mut id: u32) -> io::Result<()> {
    // SAFETY: KIND_UNREGISTER reads one u32 ID from the system descriptor.
    unsafe { call(system.as_raw_fd(), WRITE, KIND_UNREGISTER, &mut id) }.map(drop)
}

/// Reopens a live sandbox using its managed key.
pub(super) fn open_instance(system: &File, mut key: Key) -> io::Result<OwnedFd> {
    // SAFETY: REOPEN reads exactly one key and returns a fresh owned fd.
    unsafe {
        Ok(OwnedFd::from_raw_fd(call(
            system.as_raw_fd(),
            WRITE,
            REOPEN,
            &mut key,
        )?))
    }
}

/// Creates a single-carrier sandbox with the requested memory and command line.
pub(super) fn create(
    system: &File,
    kind: u32,
    memory_bytes: u64,
    command: &[u8],
) -> io::Result<OwnedFd> {
    const MAX_GUEST_TASKS: u64 = 256;
    let mut req = Create {
        kind,
        cpus: 1,
        initial: memory_bytes,
        maximum: memory_bytes,
        max_tasks: MAX_GUEST_TASKS,
        cmdline: command.as_ptr() as u64,
        len: u32::try_from(command.len()).map_err(|_| io::Error::other("command line too long"))?,
        flags: 0,
    };
    // SAFETY: Create points to the live command slice for exactly its length.
    // A successful CREATE transfers ownership of a new descriptor.
    unsafe {
        Ok(OwnedFd::from_raw_fd(call(
            system.as_raw_fd(),
            WRITE,
            CREATE,
            &mut req,
        )?))
    }
}

/// Supplies the guest's initial filesystem from an open archive.
pub(super) fn initramfs(sandbox: &OwnedFd, archive: &File) -> io::Result<()> {
    // SAFETY: SET_INITRAMFS expects the integer descriptor of a live file.
    unsafe {
        call(
            sandbox.as_raw_fd(),
            WRITE,
            SET_INITRAMFS,
            &mut archive.as_raw_fd(),
        )
    }
    .map(drop)
}

/// Publishes the key and attaches the proxy pidfd.
pub(super) fn manage(sandbox: &OwnedFd, key: Key, proxy: &OwnedFd) -> io::Result<()> {
    let mut req = Manage {
        key,
        proxy: proxy.as_raw_fd(),
        reserved: 0,
    };
    // SAFETY: Manage has the UAPI layout and its borrowed fds remain open.
    unsafe { call(sandbox.as_raw_fd(), WRITE, MANAGE, &mut req) }.map(drop)
}

/// Returns the executable descriptor for vCPU zero.
pub(super) fn carrier(sandbox: &OwnedFd) -> io::Result<OwnedFd> {
    // SAFETY: GET_VCPU_EXEC_FD reads a u32 index and returns a new owned descriptor.
    unsafe {
        Ok(OwnedFd::from_raw_fd(call(
            sandbox.as_raw_fd(),
            WRITE,
            GET_VCPU_EXEC_FD,
            &mut 0u32,
        )?))
    }
}

/// Requests termination of the sandbox and its carrier.
pub(super) fn stop(sandbox: &OwnedFd) -> io::Result<()> {
    // SAFETY: KILL reads one u32 reason code.
    unsafe { call(sandbox.as_raw_fd(), WRITE, KILL, &mut 1u32) }.map(drop)
}

/// Removes a stopped sandbox's key from the managed registry.
pub(super) fn retire(sandbox: &OwnedFd) -> io::Result<()> {
    // SAFETY: RETIRE takes no argument.
    unsafe { call(sandbox.as_raw_fd(), NONE, RETIRE, &mut ()) }.map(drop)
}

/// Waits for the fixed-size klet_exit record from the sandbox descriptor.
pub(super) fn wait_for_exit(sandbox: &OwnedFd) -> io::Result<()> {
    const EXIT_RECORD_BYTES: usize = 144;
    File::from(sandbox.try_clone()?).read_exact(&mut [0; EXIT_RECORD_BYTES])
}
