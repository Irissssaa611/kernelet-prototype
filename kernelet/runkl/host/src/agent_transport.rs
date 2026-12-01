// SPDX-License-Identifier: MPL-2.0

//! Create the two agent streams and retain their peers until the helper inherits them.

use std::{
    io,
    os::{
        fd::{AsRawFd, RawFd},
        unix::net::UnixStream,
    },
    time::Duration,
};

pub(super) struct Channels {
    pub(super) control: UnixStream,
    pub(super) io: UnixStream,
    peers: [UnixStream; 2],
}

impl Channels {
    pub(super) fn open() -> io::Result<Self> {
        let (control, remote_control) = UnixStream::pair()?;
        let (io, remote_io) = UnixStream::pair()?;
        control.set_write_timeout(Some(Duration::from_secs(8)))?;
        Ok(Self {
            control,
            io,
            peers: [remote_control, remote_io],
        })
    }

    pub(super) fn peer_fds(&self) -> [RawFd; 2] {
        self.peers.each_ref().map(AsRawFd::as_raw_fd)
    }
}
