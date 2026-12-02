// SPDX-License-Identifier: MPL-2.0

//! Prepare the workload filesystem and process inside Asterinas.
//! PID 1 sets up the root before forking.
//! PID 1 applies mounts in bundle order before making a read-only root visible to the child.

use std::{
    ffi::CString,
    fs::{self, File},
    io::{self, Write},
    os::fd::AsRawFd,
    path::{Component, Path, PathBuf},
    ptr,
};

use crate::{
    check,
    spec::{Mount, Spec, invalid},
};

/// Converts a configuration string to a C argument, rejecting embedded NUL bytes.
fn string(s: &str) -> io::Result<CString> {
    CString::new(s).map_err(|_| invalid("embedded NUL"))
}

/// Mounts a guest filesystem with the requested flags.
/// Empty data becomes a null options pointer.
pub(crate) fn mount(source: &str, dest: &str, ty: &str, flags: u64, data: &str) -> io::Result<()> {
    mount_raw(source, dest, ty, flags, data)
        .map_err(|e| io::Error::other(format!("mount {ty} on {dest}: {e}")))
}

/// Preserves the syscall errno for callers that distinguish an absent bind target.
fn mount_raw(source: &str, dest: &str, ty: &str, flags: u64, data: &str) -> io::Result<()> {
    let source = string(source)?;
    let dest = string(dest)?;
    let ty = string(ty)?;
    let data = string(data)?;
    // SAFETY: All path, type and non-null option pointers borrow live C strings.
    check(unsafe {
        libc::mount(
            source.as_ptr(),
            dest.as_ptr(),
            ty.as_ptr(),
            flags as _,
            if data.as_bytes().is_empty() {
                ptr::null()
            } else {
                data.as_ptr().cast()
            },
        )
    })?;
    Ok(())
}

/// Creates missing mountpoint directories beneath the workload root.
/// PID 1 walks each component before the workload and hooks can run. Inspecting
/// each component without following links also excludes procfs magic links.
/// Recheck on every mount because an earlier mount may have replaced an ancestor.
fn ensure_directory(path: &Path) -> io::Result<()> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(invalid("mountpoint must be absolute and contain no '..'"));
    }
    let mut prefix = PathBuf::from("/");
    for part in path.components() {
        let Component::Normal(name) = part else {
            continue;
        };
        prefix.push(name);
        match fs::symlink_metadata(&prefix) {
            Ok(meta) if meta.is_dir() => (),
            Ok(_) => {
                return Err(invalid(&format!(
                    "mountpoint component is not a directory: {}",
                    prefix.display()
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir(&prefix)?,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Creates the standard device nodes and links in the workload's private `/dev`.
/// Accept existing entries only when they name the expected device or symlink target.
fn populate_dev(dir: &Path, terminal: bool) -> io::Result<()> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    ensure_directory(&dir.join("pts"))?;
    if terminal {
        let console = dir.join("console");
        let metadata = match fs::symlink_metadata(&console) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        let metadata = crate::console_mount::detach(&console, metadata)?;
        match metadata {
            Some(meta)
                if meta.is_file()
                    || (meta.file_type().is_char_device()
                        && meta.rdev() == libc::makedev(5, 1)) => {}
            Some(_) => return Err(invalid("invalid /dev/console mount target")),
            None => {
                use std::os::unix::fs::OpenOptionsExt;
                File::options()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(console)?;
            }
        }
    }

    for (name, major, minor) in [
        ("null", 1, 3),
        ("zero", 1, 5),
        ("full", 1, 7),
        ("random", 1, 8),
        ("urandom", 1, 9),
        ("tty", 5, 0),
    ] {
        let node = dir.join(name);
        match fs::symlink_metadata(&node) {
            Ok(meta)
                if meta.file_type().is_char_device()
                    && meta.rdev() == libc::makedev(major, minor) =>
            {
                continue;
            }
            Ok(_) => return Err(invalid("unexpected inode in /dev")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let path = string(
            dir.join(name)
                .to_str()
                .ok_or_else(|| invalid("invalid /dev path"))?,
        )?;
        // SAFETY: path is a live C string and mode and device number are scalars.
        check(unsafe {
            libc::mknod(
                path.as_ptr(),
                libc::S_IFCHR | 0o666,
                libc::makedev(major, minor),
            )
        })?;
        // SAFETY: path remains a valid C string for the call.
        check(unsafe { libc::chmod(path.as_ptr(), 0o666) })?;
    }

    for (name, target) in [
        ("ptmx", "pts/ptmx"),
        ("fd", "/proc/self/fd"),
        ("stdin", "/proc/self/fd/0"),
        ("stdout", "/proc/self/fd/1"),
        ("stderr", "/proc/self/fd/2"),
    ] {
        let link = dir.join(name);
        match fs::read_link(&link) {
            Ok(existing)
                if existing == Path::new(target)
                    || (name == "ptmx" && existing == Path::new("/dev/pts/ptmx")) =>
            {
                continue;
            }
            Ok(_) => return Err(invalid("unexpected symlink in /dev")),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        std::os::unix::fs::symlink(target, link)?;
    }
    Ok(())
}

/// Passes tmpfs data to the guest kernel, making `/dev` writable only during device setup.
fn mount_tmpfs(m: &crate::spec::Mount, terminal: bool) -> io::Result<()> {
    if Path::new(&m.dest) != Path::new("/dev") {
        return mount(&m.source, &m.dest, "tmpfs", m.flags, &m.data);
    }
    mount(
        &m.source,
        &m.dest,
        "tmpfs",
        m.flags & !libc::MS_RDONLY,
        &m.data,
    )?;
    populate_dev(Path::new(&m.dest), terminal)?;
    if m.flags & libc::MS_RDONLY != 0 {
        mount(
            "",
            &m.dest,
            "",
            m.flags | libc::MS_REMOUNT | libc::MS_BIND,
            "",
        )?;
    }
    Ok(())
}

/// Checks symlinks before mounting. Ordinary links resolve within the workload chroot.
/// Procfs links can select the calling process or a private kernel object, so covering
/// the agent's referent cannot guarantee the same mount for the workload.
fn check_policy_links(dest: &Path) -> io::Result<()> {
    let mut pending = dest.to_owned();
    // The guest VFS allows at most 40 symlink traversals in one lookup.
    for _ in 0..=40 {
        let mut components = pending.components();
        let mut prefix = PathBuf::from("/");
        let mut replacement = None;
        while let Some(component) = components.next() {
            prefix.push(component);
            if !fs::symlink_metadata(&prefix)?.is_symlink() {
                continue;
            }
            let parent = prefix.parent().expect("a symlink has a parent");
            let dir = CString::new(parent.as_os_str().as_encoded_bytes())?;
            let mut info = std::mem::MaybeUninit::uninit();
            // SAFETY: dir is NUL-terminated and statfs initializes info on success.
            check(unsafe { libc::statfs(dir.as_ptr(), info.as_mut_ptr()) })?;
            if unsafe { info.assume_init() }.f_type == libc::PROC_SUPER_MAGIC {
                return Err(invalid(
                    "cannot mount through a process-dependent procfs link",
                ));
            }
            let mut target = parent.join(fs::read_link(&prefix)?);
            target.push(components.as_path());
            replacement = Some(target);
            break;
        }
        match replacement {
            Some(target) => pending = target,
            None => return Ok(()),
        }
    }
    Err(io::Error::from_raw_os_error(libc::ELOOP))
}

/// Reads the inode, type and mount ID from one pathname lookup.
fn mount_target(path: &std::ffi::CStr, lookup_flags: i32) -> io::Result<libc::statx> {
    let flags = libc::STATX_TYPE | libc::STATX_INO | libc::STATX_MNT_ID;
    let mut stat = std::mem::MaybeUninit::uninit();
    // SAFETY: path is NUL-terminated and statx initializes the output on success.
    check(unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            lookup_flags,
            flags,
            stat.as_mut_ptr(),
        )
    })?;
    let stat = unsafe { stat.assume_init() };
    if stat.stx_mask & flags != flags {
        return Err(io::Error::other("cannot identify the mount target"));
    }
    Ok(stat)
}

/// Covers an existing target inside the workload chroot. The caller pins the source
/// directory as its cwd so an earlier mask over /dev cannot change the null device.
fn mask_path(dest: &str) -> io::Result<()> {
    if !Path::new(dest).is_absolute() {
        return Err(invalid("expected an absolute mask target"));
    }
    let path = string(dest)?;
    let before = match check_policy_links(Path::new(dest)).and_then(|()| mount_target(&path, 0)) {
        Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR)) => return Ok(()),
        result => result?,
    };
    if u32::from(before.stx_mode) & libc::S_IFMT == libc::S_IFDIR {
        mount("tmpfs", dest, "tmpfs", libc::MS_RDONLY, "")?;
    } else {
        mount("null", dest, "", libc::MS_BIND, "")?;
    }
    // A dynamic filesystem can revalidate the mountpoint dentry on lookup.
    // Fail create if the workload would still see the underlying mount.
    if mount_target(&path, 0)?.stx_mnt_id == before.stx_mnt_id {
        return Err(io::Error::other("mask mount is not visible at the target"));
    }
    Ok(())
}

/// Makes one path read-only while retaining its contents and subordinate mounts.
fn readonly_path(dest: &str, root: &libc::statx) -> io::Result<()> {
    if !Path::new(dest).is_absolute() || dest.contains("..") {
        return Err(invalid("expected an absolute read-only path without '..'"));
    }
    let path = string(dest)?;
    let before = match check_policy_links(Path::new(dest)).and_then(|()| mount_target(&path, 0)) {
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(()),
        result => result?,
    };
    // chroot pins the root mount itself. Stacking a bind on top of it afterwards
    // would leave the workload using the old mount. prepare_root binds it before chroot.
    if before.stx_mnt_id != root.stx_mnt_id || before.stx_ino != root.stx_ino {
        match mount_raw(dest, dest, "", libc::MS_BIND | libc::MS_REC, "") {
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => return Ok(()),
            result => result?,
        }
        if mount_target(&path, 0)?.stx_mnt_id == before.stx_mnt_id {
            return Err(io::Error::other("bind mount is not visible at the target"));
        }
    }

    // A bind remount replaces VFS flags. Keep the restrictions inherited from
    // the original OCI mount, including noexec on a writable tmpfs.
    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: path is NUL-terminated and statvfs initializes info on success.
    check(unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) })?;
    let flags = unsafe { info.assume_init() }.f_flag;
    let inherited = flags
        & (libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC
            | libc::MS_NOATIME
            | libc::MS_NODIRATIME);
    let mut remount = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_REC | inherited;
    if flags & libc::ST_RELATIME != 0 {
        remount |= libc::MS_RELATIME;
    } else if flags & libc::ST_NOATIME == 0 {
        remount |= libc::MS_STRICTATIME;
    }
    // The libc crate omits Linux's ST_NOSYMFOLLOW. Its bit differs from MS_NOSYMFOLLOW.
    const ST_NOSYMFOLLOW: libc::c_ulong = 1 << 13;
    if flags & ST_NOSYMFOLLOW != 0 {
        remount |= libc::MS_NOSYMFOLLOW;
    }
    mount("", dest, "", remount, "")
}

/// Identifies the workload's procfs mount. An image may supply an ordinary /proc directory.
fn proc_mount_id() -> io::Result<u64> {
    let stat = mount_target(c"/proc", libc::AT_SYMLINK_NOFOLLOW)?;
    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: the static path is NUL-terminated and statfs initializes info on success.
    check(unsafe { libc::statfs(c"/proc".as_ptr(), info.as_mut_ptr()) })?;
    if u32::from(stat.stx_mode) & libc::S_IFMT != libc::S_IFDIR
        || stat.stx_attributes & libc::STATX_ATTR_MOUNT_ROOT as u64 == 0
        || unsafe { info.assume_init() }.f_type != libc::PROC_SUPER_MAGIC
    {
        return Err(invalid("expected procfs at /proc"));
    }
    Ok(stat.stx_mnt_id)
}

/// Writes an existing sysctl on that procfs. While PID 1 prepares the mount tree,
/// no workload or guest hooks can change the checked components before the open.
fn write_sysctl(proc_mount: u64, name: &str, value: &str) -> io::Result<()> {
    let mut path = String::from("/proc");
    for component in std::iter::once("sys").chain(name.split('.')) {
        if component.is_empty() || component.contains('/') {
            return Err(invalid("expected a dotted sysctl name"));
        }
        path.push('/');
        path.push_str(component);
        let stat = mount_target(&string(&path)?, libc::AT_SYMLINK_NOFOLLOW)?;
        if stat.stx_mnt_id != proc_mount || u32::from(stat.stx_mode) & libc::S_IFMT == libc::S_IFLNK
        {
            return Err(invalid("sysctl path leaves the guest procfs tree"));
        }
    }
    File::options()
        .write(true)
        .open(path)?
        .write_all(value.as_bytes())
}

/// Switches the calling process to the populated workload mount tree.
pub(crate) fn enter_root() -> io::Result<()> {
    // SAFETY: the boot snapshot provides the directory at this static C pathname.
    check(unsafe { libc::chroot(c"/rootfs".as_ptr()) })?;
    std::env::set_current_dir("/")
}

/// Returns whether an effective OCI mount covers the exact guest pathname.
fn mounted_at(mounts: &[Mount], path: &str) -> bool {
    mounts
        .iter()
        .filter(|mount| mount.ty != "mqueue")
        .any(|mount| Path::new(&mount.dest) == Path::new(path))
}

/// Restores snapshot metadata, enters `/rootfs` and applies guest mounts in OCI order.
/// Applies the read-only root remount after creating mountpoints.
/// Any error aborts startup of this sandbox, whose filesystem may already be partially
/// initialized.
pub(crate) fn prepare_root(spec: &Spec) -> io::Result<()> {
    crate::workload_root::prepare()?;
    if spec.readonly || !spec.readonly_paths.is_empty() {
        mount("/rootfs", "/rootfs", "", libc::MS_BIND | libc::MS_REC, "")?;
    }
    // The bootstrap devtmpfs supplies a trusted null device even when the workload
    // covers /dev, or mounts it with the nodev flag.
    let mask_source = if spec.masked_paths.is_empty() {
        None
    } else {
        Some(File::open("/dev")?)
    };
    enter_root()?;

    if !mounted_at(&spec.mounts, "/dev") {
        populate_dev(Path::new("/dev"), spec.terminal)?;
    }

    for m in &spec.mounts {
        // Like Kata's unified-hierarchy path, interpret the OCI cgroup request
        // using the guest's filesystem. This never mounts the host hierarchy.
        let ty = match m.ty.as_str() {
            "cgroup" => "cgroup2",
            ty => ty,
        };
        if !Path::new(&m.dest).is_absolute() {
            return Err(invalid("unsupported guest mount"));
        }
        // TODO: Mount mqueue once Asterinas implements POSIX message queues.
        // The accepted temporary policy skips the request entirely: no mount,
        // placeholder directory or modification of an existing destination.
        if ty == "mqueue" {
            continue;
        }
        if !matches!(
            ty,
            "proc" | "sysfs" | "tmpfs" | "devtmpfs" | "devpts" | "cgroup2" | "bind"
        ) {
            return Err(invalid("unsupported guest mount"));
        }
        if crate::workload_root::imported(m)? {
            continue;
        }
        ensure_directory(Path::new(&m.dest))?;
        if m.ty == "tmpfs" {
            mount_tmpfs(m, spec.terminal)?;
        } else if Path::new(&m.dest) == Path::new("/dev") {
            mount(&m.source, &m.dest, ty, m.flags & !libc::MS_RDONLY, &m.data)?;
            populate_dev(Path::new("/dev"), spec.terminal)?;
            if m.flags & libc::MS_RDONLY != 0 {
                mount(
                    "",
                    "/dev",
                    "",
                    m.flags | libc::MS_REMOUNT | libc::MS_BIND,
                    "",
                )?;
            }
        } else {
            mount(&m.source, &m.dest, ty, m.flags, &m.data)?;
        }
    }
    // Check the final view again after all caller mounts. A later mount can
    // hide an earlier devpts despite both destinations being individually valid.
    ensure_directory(Path::new("/dev/pts"))?;
    if !mounted_at(&spec.mounts, "/dev/pts") {
        mount("devpts", "/dev/pts", "devpts", 0, "")?;
    }

    let mut info = std::mem::MaybeUninit::uninit();
    // SAFETY: statfs writes one statfs record and the fixed path is a valid C string.
    check(unsafe { libc::statfs(c"/dev/pts".as_ptr(), info.as_mut_ptr()) })?;
    // SAFETY: statfs succeeded and initialized info.
    if unsafe { info.assume_init() }.f_type != libc::DEVPTS_SUPER_MAGIC {
        return Err(invalid("the final /dev/pts mount must be devpts"));
    }
    if !spec.hostname.is_empty() {
        // SAFETY: hostname provides exactly the indicated number of readable bytes.
        check(unsafe { libc::sethostname(spec.hostname.as_ptr().cast(), spec.hostname.len()) })?;
    }
    if !spec.sysctl.is_empty()
        && let Ok(proc_mount) = proc_mount_id()
    {
        // Each setting is independent. A missing interface, permission error or
        // rejected value must not prevent later writes or abort container creation.
        for (name, value) in &spec.sysctl {
            let _ = write_sysctl(proc_mount, name, value);
        }
    }
    if let Some(dev) = mask_source {
        // SAFETY: dev pins the bootstrap directory for the duration of this call.
        check(unsafe { libc::fchdir(dev.as_raw_fd()) })?;
        for path in &spec.masked_paths {
            mask_path(path).map_err(|e| io::Error::other(format!("mask {path:?}: {e}")))?;
        }
        std::env::set_current_dir("/")?;
    }
    if !spec.readonly_paths.is_empty() {
        let root = mount_target(c"/", 0)?;
        for path in &spec.readonly_paths {
            readonly_path(path, &root)
                .map_err(|e| io::Error::other(format!("readonly path {path:?}: {e}")))?;
        }
    }
    if spec.readonly {
        mount(
            "",
            "/",
            "",
            libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY,
            "",
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn mountpoints_create_missing_directories_and_preserve_existing_links() {
        let base = std::env::temp_dir()
            .canonicalize()
            .unwrap()
            .join(format!("runkl-mountpoints-{}", std::process::id()));
        fs::create_dir(&base).unwrap();
        let directory = base.join("first/deep");
        ensure_directory(&directory).unwrap();
        ensure_directory(&directory).unwrap();
        let link = base.join("alias");
        symlink("first", &link).unwrap();
        assert_eq!(
            ensure_directory(&link.join("extra")).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("first"));
        assert!(!base.join("first/extra").exists());
        fs::remove_dir_all(&base).unwrap();
    }
}
