// SPDX-License-Identifier: MPL-2.0

//! Restore bundle metadata after the guest unpacks the host-built initramfs.
//! The host supplies a private stream of records alongside the workload root.

use std::{
    ffi::CString,
    fs::File,
    io::{self, BufReader},
    path::{Component, Path},
};

use runkl_protocol::spec::RootEntry;

use crate::check;

/// Converts a metadata path under `rootfs` to an absolute C path, rejecting parent components.
fn entry_path(field: &str) -> io::Result<CString> {
    let path = Path::new(field);
    if !path.starts_with("rootfs") || !path.components().all(|c| matches!(c, Component::Normal(_)))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid snapshot metadata path",
        ));
    }
    CString::new(format!("/{field}")).map_err(Into::into)
}

/// Applies the host's ordered metadata records before mounting the workload filesystems.
/// Each hard link refers to an earlier inode.
/// Ownership precedes mode restoration because chown can clear set-ID bits.
/// Symlink timestamps and ownership apply to the link itself.
/// A malformed record or failed operation aborts preparation.
pub(crate) fn restore() -> io::Result<()> {
    let records =
        serde_json::Deserializer::from_reader(BufReader::new(File::open("/runkl.metadata")?))
            .into_iter::<RootEntry>();
    for entry in records {
        let entry = entry?;
        let name = entry_path(&entry.path)?;
        if let Some(source) = entry.hardlink.as_deref() {
            let first = entry_path(source)?;
            // SAFETY: both paths are valid C strings for the duration of link.
            check(unsafe { libc::link(first.as_ptr(), name.as_ptr()) })?;
        }
        // SAFETY: name is a live CString for the duration of lchown.
        check(unsafe { libc::lchown(name.as_ptr(), entry.uid, entry.gid) })?;
        if entry.mode & libc::S_IFMT != libc::S_IFLNK {
            // SAFETY: name remains a valid C string. Apply the mode after
            // ownership because chown can clear set-ID bits.
            check(unsafe { libc::chmod(name.as_ptr(), entry.mode & 0o7777) })?;
        }
        let ts = [
            libc::timespec {
                tv_sec: 0,
                tv_nsec: libc::UTIME_OMIT,
            },
            libc::timespec {
                tv_sec: entry.mtime,
                tv_nsec: entry.mtime_nsec,
            },
        ];
        // SAFETY: both timespecs and the NUL-terminated name remain live for the call.
        check(unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                name.as_ptr(),
                ts.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
    }
    Ok(())
}
