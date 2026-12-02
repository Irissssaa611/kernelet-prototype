// SPDX-License-Identifier: MPL-2.0

//! Open the two nonblocking streams supplied by the private guest device transport.

use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
};

fn open(path: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)
}

pub(crate) fn open_control() -> io::Result<File> {
    open("/dev/runkl-control")
}

pub(crate) fn open_io() -> io::Result<File> {
    open("/dev/runkl-io")
}
