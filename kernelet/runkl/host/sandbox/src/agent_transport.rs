// SPDX-License-Identifier: MPL-2.0

//! Validate a runtime-provided socket before attaching it to a managed sandbox.

use std::{io, os::fd::RawFd};

pub(super) fn check_socket(fd: RawFd) -> io::Result<()> {
    for (option, value) in [
        (libc::SO_TYPE, libc::SOCK_STREAM),
        (libc::SO_DOMAIN, libc::AF_UNIX),
    ] {
        let mut found = 0i32;
        let mut len = size_of::<i32>() as libc::socklen_t;
        // SAFETY: found is writable for len bytes and fd was validated above.
        if unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                option,
                (&raw mut found).cast(),
                &mut len,
            )
        } < 0
            || found != value
        {
            return Err(io::Error::other("expected Unix stream channel"));
        }
    }
    Ok(())
}
