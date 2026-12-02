// SPDX-License-Identifier: MPL-2.0

//! Temporary control and stream endpoints for the trusted guest init process.
//! PID 1 uses nonblocking reads and writes and retries on a timer.
//! The backing ABI has no readiness notification, so polling a device reports POLLERR.

use device_id::{DeviceId, MinorId};

use crate::{
    device::{Device, DeviceType, registry::char},
    events::IoEvents,
    fs::{
        devtmpfs::DevtmpfsNodeMeta,
        file::{PerOpenFileOps, StatusFlags},
        vfs::inode::FileOps,
    },
    prelude::*,
    process::{
        Process,
        signal::{PollHandle, Pollable},
    },
    util::ioctl::RawIoctl,
};

#[path = "exec_observation.rs"]
mod exec_observation;

#[derive(Debug, Clone, Copy)]
#[repr(u32)]
enum Channel {
    Control = 0,
    Io = 1,
}

impl Channel {
    fn authorize(self) -> Result<()> {
        if Process::current().is_some_and(|process| process.pid() == 1) {
            Ok(())
        } else {
            Err(errno!(
                EPERM,
                "only guest init may access the runtime channels"
            ))
        }
    }

    fn transfer_result(ret: i64) -> Result<usize> {
        match ret {
            -11 => Err(errno!(EAGAIN, "channel would block")),
            -19 => Err(errno!(ENODEV, "no endpoint configured")),
            ret if ret < 0 => Err(errno!(EIO, "runtime channel disconnected")),
            ret => Ok(ret as usize),
        }
    }
}

/// Bytes already consumed from a host stream but not yet copied into PID 1's user buffer.
struct PendingRead {
    bytes: [u8; 512],
    start: usize,
    end: usize,
}

// All opens of a given device consume the same byte stream. Keep its pending
// data across file handles, including when a read partially faults in userspace.
static RECEIVED: [Mutex<PendingRead>; 2] = [const {
    Mutex::new(PendingRead {
        bytes: [0; 512],
        start: 0,
        end: 0,
    })
}; 2];

impl Device for Channel {
    fn type_(&self) -> DeviceType {
        DeviceType::Char
    }

    fn id(&self) -> DeviceId {
        DeviceId::new(
            super::MISC_MAJOR.get().unwrap().get(),
            MinorId::new(240 + *self as u32),
        )
    }

    fn devtmpfs_meta(&self) -> Option<DevtmpfsNodeMeta> {
        Some(
            DevtmpfsNodeMeta::new(if matches!(self, Self::Control) {
                "runkl-control"
            } else {
                "runkl-io"
            })
            .unwrap(),
        )
    }

    fn open(&self) -> Result<Box<dyn PerOpenFileOps>> {
        self.authorize()?;
        Ok(Box::new(*self))
    }
}

impl Pollable for Channel {
    fn poll(&self, _mask: IoEvents, _poller: Option<&mut PollHandle>) -> IoEvents {
        // No guest wakeup or readiness probe exists for this temporary transport.
        IoEvents::ERR
    }
}

impl FileOps for Channel {
    fn read_at(&self, _: usize, writer: &mut VmWriter, _: StatusFlags) -> Result<usize> {
        self.authorize()?;
        if !writer.has_avail() {
            return Ok(0);
        }
        let mut pending = RECEIVED[*self as usize].lock();
        if pending.start == pending.end {
            let size = writer.avail().min(pending.bytes.len());
            let count = Self::transfer_result(ostd::agent_channel::agent_read(
                *self as u64,
                &mut pending.bytes[..size],
            ))?;
            if count > size {
                return Err(errno!(EIO, "invalid runtime receive length"));
            }
            pending.start = 0;
            pending.end = count;
        }
        let bytes = &pending.bytes[pending.start..pending.end];
        let n = match writer.write_fallible(&mut bytes.into()) {
            Ok(n) | Err((_, n @ 1..)) => n,
            Err((err, 0)) => return Err(err.into()),
        };
        pending.start += n;
        Ok(n)
    }

    fn write_at(&self, _: usize, reader: &mut VmReader, _: StatusFlags) -> Result<usize> {
        self.authorize()?;
        let mut bytes = [0; 512];
        let size = match reader
            .clone()
            .read_fallible(&mut bytes.as_mut_slice().into())
        {
            Ok(n) | Err((_, n @ 1..)) => n,
            Err((err, 0)) => return Err(err.into()),
        };
        if size == 0 {
            return Ok(0);
        }
        let n = Self::transfer_result(ostd::agent_channel::agent_write(
            *self as u64,
            &bytes[..size],
        ))?;
        if n > size {
            return Err(errno!(EIO, "invalid runtime send length"));
        }
        reader.skip(n);
        Ok(n)
    }
}

impl PerOpenFileOps for Channel {
    fn ioctl(&self, _path: &crate::fs::vfs::path::Path, request: RawIoctl) -> Result<i32> {
        // Private guest control ioctl. The scalar argument is PID 1's unreaped child PID.
        // Exec completion distinguishes success from a fatal signal closing the start gate.
        const QUERY_WORKLOAD_EXEC: u32 = 0x5201;
        if !matches!(self, Self::Control) || request.cmd() != QUERY_WORKLOAD_EXEC {
            return Err(errno!(ENOTTY));
        }
        self.authorize()?;
        exec_observation::query(request.arg())
    }

    fn check_seekable(&self) -> Result<()> {
        Err(errno!(ESPIPE, "runtime channels are streams"))
    }

    fn is_offset_aware(&self) -> bool {
        false
    }
}

pub(super) fn init() {
    for channel in [Channel::Control, Channel::Io] {
        char::register(Arc::new(channel)).unwrap();
    }
}
