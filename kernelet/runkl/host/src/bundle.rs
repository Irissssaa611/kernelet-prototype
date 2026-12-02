// SPDX-License-Identifier: MPL-2.0

//! Descriptor-based lookup of the OCI bundle and its root.

use std::{
    ffi::{CString, OsStr},
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

use crate::config::invalid;

/// Pins an entry with `openat2` using the caller's open flags and lookup restrictions.
pub(crate) fn open_path(dir: RawFd, name: &OsStr, flags: i32, resolve: u64) -> io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    // SAFETY: Linux reserves zero in unspecified fields of open_how.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_CLOEXEC) as u64;
    how.resolve = resolve;
    // SAFETY: the string and fully initialized open_how outlive the call.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            dir,
            name.as_ptr(),
            &how,
            size_of_val(&how),
        )
    } as RawFd;
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat2 returned a new descriptor owned by this process.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Reads config.json from the same pinned bundle directory used for relative root paths.
pub(crate) fn open_config(bundle: &File) -> io::Result<File> {
    let entry = open_path(
        bundle.as_raw_fd(),
        OsStr::new("config.json"),
        libc::O_PATH,
        libc::RESOLVE_BENEATH | libc::RESOLVE_NO_MAGICLINKS,
    )?;
    if !entry.metadata()?.is_file() {
        return Err(invalid("OCI config must be a regular file"));
    }
    File::open(handle_path(&entry))
}

/// Pins the bundle's root filesystem before traversal. Relative paths must resolve
/// beneath the bundle, and both absolute and relative root paths must be free of symlinks.
pub(crate) fn open_root(bundle: &File, root: &Path) -> io::Result<File> {
    let resolve = libc::RESOLVE_NO_SYMLINKS
        | if root.is_absolute() {
            0
        } else {
            libc::RESOLVE_BENEATH
        };
    open_path(
        bundle.as_raw_fd(),
        root.as_os_str(),
        libc::O_RDONLY | libc::O_DIRECTORY,
        resolve,
    )
}

/// Names an already opened inode through the packer's own descriptor table.
pub(crate) fn handle_path(file: &File) -> String {
    format!("/proc/self/fd/{}", file.as_raw_fd())
}
