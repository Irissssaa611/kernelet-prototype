// SPDX-License-Identifier: MPL-2.0

//! Host cgroup v2 placement for the sandbox creator and its carriers.
//! A kernel-owned directory inode carries the instance keys of its runkl users.
//! An unmarked directory belongs to the manager. All bridges update membership
//! under the endovisor device lock, independently of their CLI state roots.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, Write},
    os::{fd::AsRawFd, unix::fs::OpenOptionsExt},
    path::Path,
    time::{Duration, Instant},
};

use rustix::{
    fs::{self as sys, AtFlags, Mode, OFlags, ResolveFlags, XattrFlags},
    io::Errno,
};

use super::Key;

const USERS: &str = "trusted.runkl.instances";

/// Opens the unified hierarchy visible to the manager.
fn root() -> io::Result<File> {
    let mount = File::open("/sys/fs/cgroup")?;
    if sys::fstatfs(&mount)?.f_type != libc::CGROUP2_SUPER_MAGIC {
        return Err(io::Error::other("a cgroup v2 mount is required"));
    }
    Ok(mount)
}

/// Resolves one component beneath a pinned directory, including pseudo-files
/// such as cgroup.procs. Reject overmounts and symbolic links.
fn open(parent: &File, name: &str, flags: OFlags) -> io::Result<File> {
    Ok(sys::openat2(
        parent,
        name,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?
    .into())
}

/// Validates an absolute path from either the OCI bundle or the state journal.
fn components(path: &str) -> io::Result<impl Iterator<Item = &str>> {
    let relative = path
        .strip_prefix('/')
        .ok_or_else(|| io::Error::other("invalid cgroup path"))?;
    if relative
        .split('/')
        .any(|part| matches!(part, "" | "." | ".."))
    {
        return Err(io::Error::other("invalid cgroup path component"));
    }
    Ok(relative.split('/'))
}

/// Reads the ownership marker from the actual cgroup inode. A replacement group
/// at the same path will have its own marker, even after interrupted cleanup.
fn users(group: &File) -> io::Result<Option<Vec<Key>>> {
    let len = match sys::fgetxattr_query(group, USERS) {
        Ok(len) => len,
        Err(Errno::NODATA) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let mut data = vec![0; len];
    let read = sys::fgetxattr(group, USERS, &mut data[..])?;
    let (keys, remainder) = data[..read].as_chunks::<16>();
    if !remainder.is_empty() || keys.is_empty() {
        return Err(io::Error::other("invalid runkl cgroup ownership marker"));
    }
    Ok(Some(keys.to_vec()))
}

/// Adds this instance to an existing group or marks a newly created directory.
fn acquire(parent: &File, name: &str, key: &Key, intermediate: bool) -> io::Result<File> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY;
    let (group, created) = match open(parent, name, flags) {
        Ok(group) => (group, false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let created = match sys::mkdirat(parent, name, Mode::from_raw_mode(0o755)) {
                Ok(()) => true,
                Err(Errno::EXIST) => false,
                Err(e) => return Err(e.into()),
            };
            (open(parent, name, flags)?, created)
        }
        Err(e) => return Err(e),
    };

    if created {
        if let Err(err) = sys::fsetxattr(&group, USERS, key, XattrFlags::CREATE) {
            sys::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
            return Err(err.into());
        }
    } else if let Some(mut keys) = users(&group)? {
        if !keys.contains(key) {
            keys.push(*key);
            sys::fsetxattr(&group, USERS, keys.as_flattened(), XattrFlags::REPLACE)?;
        }
    } else {
        return Ok(group);
    }

    if intermediate {
        // Delegate the memory controller through owned intermediate directories
        // so the grant is charged at the leaf whenever the manager delegated it.
        let mut controllers = String::new();
        open(&group, "cgroup.controllers", OFlags::RDONLY)?.read_to_string(&mut controllers)?;
        if controllers.split_whitespace().any(|name| name == "memory") {
            open(&group, "cgroup.subtree_control", OFlags::WRONLY)?.write_all(b"+memory")?;
        }
    }
    Ok(group)
}

/// Joins a pinned cgroup as the calling process.
pub(super) fn join(group: &File) -> io::Result<()> {
    open(group, "cgroup.procs", OFlags::WRONLY)?.write_all(b"0")
}

/// Records the exact target before acquiring any group. Partial creates are
/// unwound by the same idempotent delete path as successfully booted sandboxes.
pub(super) fn enter(
    membership: &str,
    target: &Path,
    instance: &Path,
    key: &Key,
) -> io::Result<File> {
    let target_str = target
        .to_str()
        .ok_or_else(|| io::Error::other("invalid OCI cgroup path"))?;
    let mut names = components(target_str)?.peekable();
    let mount = root()?;
    let mut original = mount.try_clone()?;
    if membership != "/" {
        for name in components(membership)? {
            original = open(&original, name, OFlags::RDONLY | OFlags::DIRECTORY)?;
        }
    }
    // Publishing the key also syncs the instance directory. Until then no
    // cgroup has been touched and cleanup has nothing to reclaim.
    let mut journal = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(instance.with_extension("placement"))?;
    journal.write_all(target_str.as_bytes())?;
    journal.sync_all()?;
    super::publish_key(instance, key)?;

    let mut group = mount;
    while let Some(name) = names.next() {
        group = acquire(&group, name, key, names.peek().is_some())?;
    }
    join(&group)?;
    Ok(original)
}

/// Waits for Linux to remove exiting tasks from a runtime-owned cgroup.
///
/// Endovisor publishes exit from a carrier's `exit_task_work()`, before Linux
/// reaches `cgroup_exit()`. The exit record alone therefore cannot authorize `rmdir`.
/// Keep the ownership journal on timeout so a later delete can finish cleanup.
fn wait_empty(group: &File) -> io::Result<()> {
    let mut events = open(group, "cgroup.events", OFlags::RDONLY)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut contents = String::new();
    loop {
        contents.clear();
        events.rewind()?;
        events.read_to_string(&mut contents)?;
        if contents.lines().any(|line| line == "populated 0") {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "host cgroup is still populated after sandbox exit",
            ));
        }
        // Reading cgroup.events arms kernfs notification. A population change
        // between the read and poll remains visible, without a polling delay.
        let mut event = libc::pollfd {
            fd: events.as_raw_fd(),
            events: libc::POLLPRI | libc::POLLERR,
            revents: 0,
        };
        // SAFETY: event is one initialized pollfd backed by the live events file.
        if unsafe { libc::poll(&mut event, 1, remaining.as_millis().max(1) as i32) } < 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }
}

/// Drops this instance's references from the leaf back to the root. If another
/// user holds a runtime-created group, leave it in place. An occupied group
/// that cannot yet be removed keeps its final reference for a later delete.
pub(super) fn release(path: &str, key: &Key) -> io::Result<()> {
    let mut parent = root()?;
    let mut ancestors = Vec::new();
    for name in components(path)? {
        let group = match open(&parent, name, OFlags::RDONLY | OFlags::DIRECTORY) {
            Ok(group) => group,
            // A failed create may have reached a missing, non-directory or
            // overmounted component. We acquired only its reachable ancestors.
            Err(e)
                if matches!(
                    e.raw_os_error(),
                    Some(libc::ENOENT | libc::ENOTDIR | libc::EXDEV | libc::ELOOP)
                ) =>
            {
                break;
            }
            Err(e) => return Err(e),
        };
        ancestors.push((parent, name));
        parent = group;
    }
    for (dir, name) in ancestors.into_iter().rev() {
        if let Some(mut keys) = users(&parent)?
            && let Some(index) = keys.iter().position(|member| member == key)
        {
            keys.swap_remove(index);
            if keys.is_empty() {
                wait_empty(&parent)?;
                match sys::unlinkat(&dir, name, AtFlags::REMOVEDIR) {
                    Ok(()) | Err(Errno::NOENT) => (),
                    Err(e) => return Err(e.into()),
                }
            } else {
                sys::fsetxattr(&parent, USERS, keys.as_flattened(), XattrFlags::REPLACE)?;
            }
        }
        parent = dir;
    }
    Ok(())
}
