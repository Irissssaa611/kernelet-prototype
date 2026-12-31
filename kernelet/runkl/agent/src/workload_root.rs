// SPDX-License-Identifier: MPL-2.0

//! Mount the private TypedIO Block disk before entering the workload's root.

use std::{
    fs::{self, File, Metadata},
    io,
    os::unix::fs::MetadataExt,
};

use runkl_protocol::spec::{self, Mount};

use crate::{filesystem::mount, spec::invalid};

const ETC: &str = "/disk/rootfs/etc";
const CREATED_ETC: &str = "/disk/created-etc";

/// Inspect the entry itself, including a dangling symlink.
fn entry(path: &str) -> io::Result<Option<Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Restore the underlying directory before exposing the disk to another task.
/// The extra links live outside the workload root, on the same filesystem.
/// They survive forced teardown and identify exactly which placeholders we own.
fn restore(name: &str) -> io::Result<()> {
    let target = format!("{ETC}/{name}");
    let placeholder = format!("/disk/placeholder-{name}");
    let saved = format!("/disk/saved-{name}");
    if let Some(pin) = entry(&placeholder)? {
        if let Some(current) = entry(&target)? {
            if current.ino() != pin.ino() {
                return Err(invalid("configuration mountpoint was replaced"));
            }
            fs::remove_file(&target)?;
        }
        fs::remove_file(&placeholder)?;
    }
    if entry(&saved)?.is_some() {
        if entry(&target)?.is_some() {
            return Err(invalid(
                "cannot restore configuration symlink over a new entry",
            ));
        }
        fs::rename(saved, target)?;
    }
    Ok(())
}

/// A normal file is already a mountpoint, including an alias of another file.
/// Move a symlink aside so the bind cannot follow it to another destination.
fn prepare_target(name: &str) -> io::Result<bool> {
    let target = format!("{ETC}/{name}");
    if let Some(meta) = entry(&target)? {
        if meta.is_file() {
            return Ok(false);
        }
        if !meta.is_symlink() {
            return Err(invalid("invalid configuration-file destination"));
        }
        fs::rename(&target, format!("/disk/saved-{name}"))?;
    }
    let placeholder = format!("/disk/placeholder-{name}");
    File::create_new(&placeholder)?;
    fs::hard_link(placeholder, target)?;
    Ok(true)
}

pub(crate) fn prepare(mounts: &[Mount], readonly: bool) -> io::Result<()> {
    mount("/dev/vda", "/disk", "ext2", 0, "")?;
    let imports = mounts.iter().filter(|m| m.ty == "bind");
    let has_imports = imports.clone().next().is_some();
    if has_imports && entry(ETC)?.is_none() {
        if entry(CREATED_ETC)?.is_none() {
            File::create_new(CREATED_ETC)?;
        }
        fs::create_dir(ETC)?;
    }
    let mut has_placeholders = false;
    if entry(ETC)?.is_some_and(|meta| meta.is_dir()) {
        let etc = File::open(ETC)?;
        let mtime = etc.metadata()?.modified()?;
        for name in spec::CONFIG_IMPORTS {
            restore(name)?;
        }
        for m in imports.clone() {
            has_placeholders |= prepare_target(import_name(m)?)?;
        }
        if etc.metadata()?.modified()? != mtime {
            etc.set_modified(mtime)?;
        }
    } else if has_imports {
        return Err(invalid("invalid configuration directory"));
    }

    if !has_imports && entry(CREATED_ETC)?.is_some() {
        // Retain any other files the workload added to the new directory.
        match fs::remove_dir(ETC) {
            Ok(()) => (),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
                ) => {}
            Err(err) => return Err(err),
        }
        fs::remove_file(CREATED_ETC)?;
    }

    // Keep formatter and mountpoint bookkeeping outside the workload.
    mount("/disk/rootfs", "/rootfs", "", libc::MS_BIND, "")?;
    if has_imports {
        // Restoration uses /etc on the next attachment. Pin that directory
        // as a mountpoint so a writable workload cannot rename it away.
        if !readonly && (has_placeholders || entry(CREATED_ETC)?.is_some()) {
            mount("/rootfs/etc", "/rootfs/etc", "", libc::MS_BIND, "")?;
        }
        fs::create_dir("/imports")?;
        mount("/dev/vdb", "/imports", "ext2", 0, "")?;
        for m in imports {
            mount_import(m)?;
        }
    }
    Ok(())
}

fn import_name(m: &Mount) -> io::Result<&str> {
    spec::import_name(&m.dest).ok_or_else(|| invalid("unsupported guest bind mount"))
}

/// A separate guest bind mount keeps each import's access flags independent of root.readonly.
fn mount_import(m: &Mount) -> io::Result<()> {
    let name = import_name(m)?;
    let target = format!("/rootfs/etc/{name}");
    let source = format!("/imports/{name}");
    mount(&source, &target, "", libc::MS_BIND, "")?;
    mount(
        "",
        &target,
        "",
        libc::MS_BIND | libc::MS_REMOUNT | m.flags,
        "",
    )
}
