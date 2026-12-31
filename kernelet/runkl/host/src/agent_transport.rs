// SPDX-License-Identifier: MPL-2.0

//! Each proxy owns two ephemeral host ports until PID 1 connects from its assigned CID.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    },
    process::Child,
    sync::mpsc::Receiver,
    time::{Duration, Instant},
};

use crate::unix;

// Requests from endovisor/uapi/klet_vsock.h.
const VSOCK_IOC: u32 = 0xb8;
const BIND: libc::c_ulong = libc::_IOW::<u32>(VSOCK_IOC, 0);
const LISTEN: libc::c_ulong = libc::_IOW::<u32>(VSOCK_IOC, 1);
const ACCEPT: libc::c_ulong = libc::_IOWR::<Accept>(VSOCK_IOC, 2);
const SHUTDOWN: libc::c_ulong = libc::_IOW::<u32>(VSOCK_IOC, 4);
const GETNAME: libc::c_ulong = libc::_IOR::<Address>(VSOCK_IOC, 5);

#[repr(C)]
#[derive(Default)]
struct Address {
    cid: u32,
    port: u32,
}

#[repr(C)]
struct Accept {
    flags: i32,
    fd: i32,
    peer: Address,
}

pub(super) struct Listener {
    file: File,
    port: u32,
}

pub(super) fn guest_cid() -> io::Result<u32> {
    const FIRST_GUEST: u32 = libc::VMADDR_CID_HOST + 1;
    let mut random = [0; 4];
    File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(FIRST_GUEST + u32::from_ne_bytes(random) % (libc::VMADDR_CID_ANY - FIRST_GUEST))
}

pub(super) enum ChannelKind<'a> {
    Control,
    Data(&'a Receiver<String>),
}

impl Listener {
    pub(super) fn port(&self) -> u32 {
        self.port
    }

    pub(super) fn bind() -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/dev/klet-vsock")?;
        let mut addr = Address::default();
        // SAFETY: Each request borrows the indicated UAPI field or output record for this call.
        unsafe {
            unix::check(libc::ioctl(file.as_raw_fd(), BIND, &0u32))?;
            unix::check(libc::ioctl(file.as_raw_fd(), GETNAME, &raw mut addr))?;
            unix::check(libc::ioctl(file.as_raw_fd(), LISTEN, &8u32))?;
        }
        Ok(Self {
            file,
            port: addr.port,
        })
    }

    pub(super) fn accept(
        self,
        cid: u32,
        bridge: &mut Child,
        deadline: Instant,
        kind: ChannelKind<'_>,
    ) -> io::Result<File> {
        while Instant::now() < deadline {
            if let ChannelKind::Data(errors) = kind
                && let Ok(message) = errors.try_recv()
            {
                return Err(io::Error::other(message));
            }
            if let Some(status) = bridge.try_wait()? {
                return Err(io::Error::other(format!(
                    "sandbox exited during Vsock setup ({status})"
                )));
            }
            if !unix::readable(self.file.as_raw_fd(), Duration::from_millis(100))? {
                continue;
            }
            let mut req = Accept {
                flags: libc::O_CLOEXEC
                    | match kind {
                        ChannelKind::Control => libc::O_NONBLOCK,
                        ChannelKind::Data(_) => 0,
                    },
                fd: -1,
                peer: Address::default(),
            };
            // SAFETY: ACCEPT fills this record and transfers one fresh fd on success.
            let stream = unsafe {
                unix::check(libc::ioctl(self.file.as_raw_fd(), ACCEPT, &raw mut req))?;
                File::from_raw_fd(req.fd)
            };
            if req.peer.cid == cid {
                return Ok(stream);
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "agent Vsock setup timed out",
        ))
    }
}

pub(super) fn shutdown_write(file: &File) -> io::Result<()> {
    // SAFETY: SHUTDOWN reads a single direction from the supplied integer.
    unsafe {
        unix::check(libc::ioctl(file.as_raw_fd(), SHUTDOWN, &libc::SHUT_WR))?;
    }
    Ok(())
}

/// Control writes use a nonblocking descriptor with a deadline.
/// The stdin and output workers share the blocking data stream.
pub(super) fn write_frame(stream: &mut File, mut frame: &[u8]) -> io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(8);
    while !frame.is_empty() {
        match stream.write(frame) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => frame = &frame[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let mut poll = libc::pollfd {
                    fd: stream.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                let left = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as i32;
                // SAFETY: poll points to one writable record for this descriptor.
                if left == 0 || unix::check(unsafe { libc::poll(&raw mut poll, 1, left) })? == 0 {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
