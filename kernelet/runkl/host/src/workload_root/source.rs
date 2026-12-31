// SPDX-License-Identifier: MPL-2.0

//! Validate pinned source inodes and watch them across creation hooks.

use std::{
    ffi::{CString, OsString},
    fs::{self, File, Metadata},
    io::{self, Read},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
};

use crate::{bundle, config};

/// Checks ctime, mode and size against the metadata captured before importing an inode.
pub(super) fn unchanged(file: &File, before: &Metadata) -> io::Result<()> {
    let now = file.metadata()?;
    if (now.ctime(), now.ctime_nsec(), now.mode(), now.size())
        != (
            before.ctime(),
            before.ctime_nsec(),
            before.mode(),
            before.size(),
        )
    {
        return Err(config::invalid(
            "bundle changed while importing the root filesystem",
        ));
    }
    Ok(())
}

/// Rejects Linux access restrictions that have no guest representation.
pub(super) fn check_inode_flags(file: &File) -> io::Result<()> {
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: file pins the inode and statx fills the output on success.
    if unsafe {
        libc::statx(
            file.as_raw_fd(),
            c"".as_ptr(),
            libc::AT_EMPTY_PATH | libc::AT_SYMLINK_NOFOLLOW,
            libc::STATX_BASIC_STATS,
            stat.as_mut_ptr(),
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the successful statx call initialized the output record.
    let stat = unsafe { stat.assume_init() };
    if stat.stx_attributes
        & (libc::STATX_ATTR_IMMUTABLE | libc::STATX_ATTR_APPEND | libc::STATX_ATTR_VERITY) as u64
        != 0
    {
        return Err(config::invalid(
            "block import cannot preserve immutable, append-only, or verity-protected filesystem entries",
        ));
    }
    Ok(())
}

/// Inspects a symlink itself without dereferencing its target.
pub(super) fn check_link_xattrs(path: &Path) -> io::Result<()> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    require_no_xattrs(|buffer, size| {
        // SAFETY: path is live and the caller supplies a buffer of size bytes.
        unsafe { libc::llistxattr(path.as_ptr(), buffer, size) }
    })
}

/// Inspects the inode pinned by an O_PATH or directory descriptor.
pub(super) fn check_file_xattrs(file: &File) -> io::Result<()> {
    let path = CString::new(bundle::handle_path(file))?;
    require_no_xattrs(|buffer, size| {
        // SAFETY: procfs names the pinned inode; the buffer has size bytes.
        unsafe { libc::listxattr(path.as_ptr(), buffer, size) }
    })
}

/// Rejects extended attributes that the guest cannot preserve.
fn require_no_xattrs(mut list: impl FnMut(*mut libc::c_char, usize) -> isize) -> io::Result<()> {
    let mut list_size_bytes = list(std::ptr::null_mut(), 0);
    if list_size_bytes > 0 {
        // OverlayFS's size query includes private backing-store attributes that
        // it filters out when filling the list. Inspect the actual list before
        // rejecting the inode. Bound allocation by Linux's XATTR_LIST_MAX.
        if list_size_bytes > 65536 {
            return Err(config::invalid(
                "filesystem extended attribute list exceeds 64 KiB",
            ));
        }
        let mut names = vec![0; list_size_bytes as usize];
        list_size_bytes = list(names.as_mut_ptr(), names.len());
    }
    if list_size_bytes < 0 {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ENOTSUP) {
            return Err(e);
        }
    } else if list_size_bytes > 0 {
        return Err(config::invalid(
            "block import cannot preserve extended attributes on a filesystem entry",
        ));
    }
    Ok(())
}

/// Sorts a directory by raw filename so repeated walks choose the same traversal order
/// and the same first name for each hardlinked inode.
pub(super) fn sorted_entries(
    dir: &File,
    name_budget: &mut usize,
) -> io::Result<std::vec::IntoIter<OsString>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(bundle::handle_path(dir))? {
        let name = entry?.file_name();
        *name_budget = name_budget
            .checked_sub(size_of::<OsString>() + name.as_bytes().len())
            .ok_or_else(|| config::invalid("root directory entries exceed the metadata budget"))?;
        names.push(name);
    }
    names.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
    Ok(names.into_iter())
}

/// A single inotify queue tracks local changes while host creation hooks can observe the live root.
pub(super) struct RootWatch(File);

impl RootWatch {
    /// Opens a nonblocking event queue.
    /// The helper will not inherit it on exec.
    pub(super) fn new() -> io::Result<Self> {
        // SAFETY: Both flags are valid for inotify_init1, which takes no pointers.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: inotify_init1 returned a fresh descriptor owned by this process.
        Ok(Self(unsafe { File::from_raw_fd(fd) }))
    }

    /// Watches the pinned inode so a hook's write remains visible after it restores file contents.
    pub(super) fn add(&self, inode: &File) -> io::Result<()> {
        let path = CString::new(bundle::handle_path(inode))?;
        let events = libc::IN_MODIFY
            | libc::IN_ATTRIB
            | libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE
            | libc::IN_MOVE_SELF;
        // SAFETY: The queue and the inode named through procfs are live, and path is NUL-terminated.
        if unsafe { libc::inotify_add_watch(self.0.as_raw_fd(), path.as_ptr(), events) } < 0 {
            return Err(io::Error::other(format!(
                "cannot watch rootfs for creation hooks: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(())
    }

    /// Rejects every queued event, including watch removal, unmount and queue overflow.
    pub(super) fn check(&self) -> io::Result<()> {
        let mut buf = [0; 4096];
        loop {
            match (&self.0).read(&mut buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
                Ok(_) => {
                    return Err(config::invalid(
                        "creation hooks changed boot inputs; the monitored root did not stay unchanged",
                    ));
                }
            }
        }
    }
}

pub(super) fn check_root(rootfs: &File) -> io::Result<()> {
    check_inode_flags(rootfs)?;
    check_file_xattrs(rootfs)?;
    let mut statfs = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: rootfs is live and fstatvfs initializes the output on success.
    if unsafe { libc::fstatvfs(rootfs.as_raw_fd(), statfs.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fstatvfs succeeded and initialized statfs.
    let flags = unsafe { statfs.assume_init() }.f_flag;
    if flags & (libc::ST_NOEXEC | libc::ST_NODEV | libc::ST_NOSUID) != 0 {
        return Err(config::invalid(
            "block import cannot preserve nosuid/nodev/noexec flags of the source mount",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_xattrs_do_not_reject_overlay_entries() {
        let mut calls = 0;
        require_no_xattrs(|buffer, size| {
            calls += 1;
            if buffer.is_null() {
                assert_eq!(size, 0);
                21
            } else {
                assert_eq!(size, 21);
                0
            }
        })
        .unwrap();
        assert_eq!(calls, 2);
    }

    #[test]
    fn visible_xattrs_remain_unsupported() {
        assert!(require_no_xattrs(|_, _| 21).is_err());
    }
}
