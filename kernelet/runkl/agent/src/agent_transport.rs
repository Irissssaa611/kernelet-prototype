// SPDX-License-Identifier: MPL-2.0

//! Connect to the proxy before unsharing namespaces or starting any workload code.

use std::{
    env,
    fs::File,
    io,
    os::fd::{AsRawFd, FromRawFd},
};

use crate::{check, nonblock};

pub(crate) fn connect(name: &str) -> io::Result<File> {
    let port = env::var(name)
        .map_err(io::Error::other)?
        .parse()
        .map_err(io::Error::other)?;
    let addr = libc::sockaddr_vm {
        svm_family: libc::AF_VSOCK as _,
        svm_reserved1: 0,
        svm_cid: libc::VMADDR_CID_HOST,
        svm_port: port,
        svm_zero: [0; 4],
    };
    // SAFETY: socket returns a fresh descriptor and connect borrows a complete sockaddr_vm.
    let file = unsafe {
        let fd = check(libc::socket(
            libc::AF_VSOCK,
            libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
            0,
        ))?;
        let file = File::from_raw_fd(fd);
        check(libc::connect(
            file.as_raw_fd(),
            (&raw const addr).cast(),
            size_of_val(&addr) as _,
        ))?;
        file
    };
    nonblock(&file)?;
    Ok(file)
}
