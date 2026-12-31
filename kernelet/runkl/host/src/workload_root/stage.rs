// SPDX-License-Identifier: MPL-2.0

//! Build a private tree so the formatter never walks the mutable bundle.

use std::{
    ffi::{CString, OsStr, OsString},
    fs::{self, File, Metadata},
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{self as unix_fs, MetadataExt, PermissionsExt},
        },
    },
    path::Path,
};

use sha2::{Digest, Sha256};

use super::{BLOCK_SIZE_BYTES, source};
use crate::{bundle, config};

const MAX_IMPORT_BYTES: u64 = 1 << 30;
const MAX_PENDING_LINKS: usize = 256;
const MAX_METADATA_BYTES: usize = 32 << 20;

#[derive(Default)]
pub(super) struct Tree {
    pub(super) bytes: u64,
    pub(super) entries: u64,
    pub(super) identity: Option<[u8; 32]>,
}

pub(super) enum Monitor<'a> {
    Unmonitored,
    Capture(&'a source::RootWatch),
    Recheck,
}

/// A second walk after host hooks verifies the pinned source without reading a mounted disk.
pub(super) fn walk(directory: &File, stage: Option<&Path>, monitor: Monitor) -> io::Result<Tree> {
    let mut fingerprint = match monitor {
        Monitor::Unmonitored => None,
        Monitor::Capture(_) | Monitor::Recheck => Some(SourceFingerprint::default()),
    };
    if let Some(root) = staged_path(stage, b"rootfs") {
        fs::create_dir(root)?;
    }
    let staging = stage.map(fs::metadata).transpose()?;
    let mut name_budget = MAX_METADATA_BYTES;
    if let Monitor::Capture(watch) = monitor {
        watch.add(directory)?;
    }
    let root_meta = directory.metadata()?;
    if let Some(fingerprint) = fingerprint.as_mut() {
        fingerprint.record(b"rootfs", &root_meta);
    }
    let mut stack = vec![Directory {
        inode: directory.try_clone()?,
        entries: source::sorted_entries(directory, &mut name_budget)?,
        path: b"rootfs".to_vec(),
        meta: root_meta,
    }];
    let mut scan = Scan {
        stage,
        staging,
        monitor,
        fingerprint,
        name_budget,
        links: Links::new(),
        tree: Tree::default(),
    };
    while let Some(dir) = stack.last_mut() {
        let Some(leaf) = dir.entries.next() else {
            let dir = stack.pop().unwrap();
            source::unchanged(&dir.inode, &dir.meta)?;
            if let Some(path) = staged_path(stage, &dir.path) {
                attributes(&path, &dir.meta)?;
            }
            continue;
        };
        if let Some(child) = scan.visit(dir, leaf)? {
            stack.push(child);
        }
    }
    scan.tree.identity = scan.fingerprint.map(|hash| hash.0.finalize().into());
    Ok(scan.tree)
}

struct Scan<'a> {
    stage: Option<&'a Path>,
    staging: Option<Metadata>,
    monitor: Monitor<'a>,
    fingerprint: Option<SourceFingerprint>,
    name_budget: usize,
    links: Links,
    tree: Tree,
}

impl Scan<'_> {
    fn visit(&mut self, dir: &Directory, leaf: OsString) -> io::Result<Option<Directory>> {
        let directory = &dir.inode;
        let prefix = &dir.path;
        let child = bundle::open_path(
            directory.as_raw_fd(),
            &leaf,
            libc::O_PATH | libc::O_NOFOLLOW,
            libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV,
        )?;
        let stat = child.metadata()?;
        let mut name = prefix.to_owned();
        name.push(b'/');
        name.extend(leaf.as_bytes());
        std::str::from_utf8(&name).map_err(|_| config::invalid("non-UTF-8 name in rootfs"))?;
        if self
            .staging
            .as_ref()
            .is_some_and(|st| st.dev() == stat.dev() && st.ino() == stat.ino())
        {
            return Err(config::invalid(
                "runtime state must be outside the workload root",
            ));
        }
        if name.len() >= libc::PATH_MAX as usize {
            return Err(config::invalid("rootfs path exceeds PATH_MAX"));
        }
        self.tree.entries += 1;
        self.check_entry(directory, &leaf, &child, &name, &stat)?;
        if stage_alias(&mut self.links, &child, &stat, &name, self.stage)? {
            return Ok(None);
        }
        let destination = staged_path(self.stage, &name);
        if stat.is_dir() {
            if let Some(path) = destination {
                fs::create_dir(path)?;
            }
            return Ok(Some(Directory {
                entries: source::sorted_entries(&child, &mut self.name_budget)?,
                inode: child,
                path: name,
                meta: stat,
            }));
        }
        self.stage_inode(&child, &stat, &name, destination.as_deref())?;
        source::unchanged(&child, &stat)?;
        if let Some(path) = destination {
            attributes(&path, &stat)?;
        }
        Ok(None)
    }

    fn check_entry(
        &mut self,
        directory: &File,
        leaf: &OsStr,
        child: &File,
        name: &[u8],
        stat: &Metadata,
    ) -> io::Result<()> {
        source::check_inode_flags(child)?;
        let kind = stat.mode() & libc::S_IFMT;
        if let Some(fingerprint) = self.fingerprint.as_mut() {
            fingerprint.record(name, stat);
        }
        if let Monitor::Capture(watch) = self.monitor
            && matches!(kind, libc::S_IFREG | libc::S_IFDIR)
        {
            watch.add(child)?;
        }
        if kind == libc::S_IFLNK {
            source::check_link_xattrs(&Path::new(&bundle::handle_path(directory)).join(leaf))?;
        } else {
            source::check_file_xattrs(child)?;
        }
        Ok(())
    }

    fn stage_inode(
        &mut self,
        child: &File,
        stat: &Metadata,
        name: &[u8],
        destination: Option<&Path>,
    ) -> io::Result<()> {
        match stat.mode() & libc::S_IFMT {
            libc::S_IFREG => {
                self.tree.bytes = account_file(self.tree.bytes, stat.size())?;
                stage_file(child, stat.size(), destination, self.fingerprint.as_mut())
            }
            libc::S_IFLNK => stage_symlink(child, name, destination),
            libc::S_IFCHR | libc::S_IFBLK | libc::S_IFIFO => {
                if let Some(path) = destination {
                    stage_special(path, stat)?;
                }
                Ok(())
            }
            _ => Err(config::invalid(
                "cannot import a live socket or unknown file type",
            )),
        }
    }
}

/// The first staged name and pinned inode for a set of hardlink aliases.
struct Hardlink {
    remaining: u64,
    file: File,
    path: Vec<u8>,
    metadata: Metadata,
}

/// Identifies the source inodes and their change timestamps in traversal order.
#[derive(Default)]
struct SourceFingerprint(Sha256);

impl SourceFingerprint {
    /// Includes the path length so two different component sequences have distinct encodings.
    fn record(&mut self, name: &[u8], stat: &Metadata) {
        self.0.update((name.len() as u64).to_le_bytes());
        self.0.update(name);
        self.0.update(stat.dev().to_le_bytes());
        self.0.update(stat.ino().to_le_bytes());
        self.0.update(stat.size().to_le_bytes());
        self.0.update(stat.ctime().to_le_bytes());
        self.0.update(stat.ctime_nsec().to_le_bytes());
    }
}

/// Apply ownership before restoring set-ID bits.
/// Never follow a staged symlink.
pub(super) fn attributes(path: &Path, meta: &Metadata) -> io::Result<()> {
    // The guest reads only the unsigned 32-bit seconds field of the ext2 inode.
    if u32::try_from(meta.mtime()).is_err() {
        return Err(config::invalid(format!(
            "mtime {} outside guest ext2 range at {}",
            meta.mtime(),
            path.display()
        )));
    }
    unix_fs::lchown(path, Some(meta.uid()), Some(meta.gid()))?;
    if !meta.is_symlink() {
        fs::set_permissions(path, fs::Permissions::from_mode(meta.mode()))?;
    }
    let name = CString::new(path.as_os_str().as_bytes())?;
    let ts = libc::timespec {
        tv_sec: meta.mtime(),
        tv_nsec: meta.mtime_nsec(),
    };
    // SAFETY: name is terminated and both timestamps are live for this call.
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            name.as_ptr(),
            [ts, ts].as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

type Links = std::collections::HashMap<(u64, u64), Hardlink>;

fn staged_path(stage: Option<&Path>, name: &[u8]) -> Option<std::path::PathBuf> {
    stage.map(|dir| dir.join(OsStr::from_bytes(name)))
}

/// Return true when this name was linked to a previously staged inode.
fn stage_alias(
    links: &mut Links,
    child: &File,
    stat: &Metadata,
    name: &[u8],
    stage: Option<&Path>,
) -> io::Result<bool> {
    if stat.is_dir() || stat.nlink() <= 1 {
        return Ok(false);
    }
    let key = (stat.dev(), stat.ino());
    if let Some(first) = links.get_mut(&key) {
        // mke2fs -d emits a distinct inode for each symlink name.
        if stat.is_symlink() {
            return Err(config::invalid(
                "cannot preserve hardlinked symlinks in a block import",
            ));
        }
        source::unchanged(&first.file, &first.metadata)?;
        if let (Some(old), Some(new)) = (staged_path(stage, &first.path), staged_path(stage, name))
        {
            fs::hard_link(old, new)?;
        }
        first.remaining -= 1;
        if first.remaining == 0 {
            links.remove(&key);
        }
        return Ok(true);
    }
    // The descriptor prevents inode reuse while later aliases are staged.
    // External aliases may never be visited.
    // Bound pinned descriptors to avoid exhausting the file table.
    if links.len() >= MAX_PENDING_LINKS {
        return Err(config::invalid(format!(
            "too many concurrently unresolved rootfs hardlinks (limit {MAX_PENDING_LINKS})"
        )));
    }
    links.insert(
        key,
        Hardlink {
            remaining: stat.nlink() - 1,
            file: child.try_clone()?,
            path: name.to_vec(),
            metadata: stat.clone(),
        },
    );
    Ok(false)
}

fn stage_file(
    child: &File,
    size: u64,
    destination: Option<&Path>,
    mut fingerprint: Option<&mut SourceFingerprint>,
) -> io::Result<()> {
    let mut source = File::open(bundle::handle_path(child))?.take(size);
    let mut out = destination.map(File::create_new).transpose()?;
    let mut buffer = [0; 65536];
    while source.limit() > 0 {
        let n = source.read(&mut buffer)?;
        if n == 0 {
            return Err(config::invalid("rootfs file truncated during import"));
        }
        if let Some(file) = &mut out {
            file.write_all(&buffer[..n])?;
        }
        if let Some(hash) = &mut fingerprint {
            hash.0.update(&buffer[..n]);
        }
    }
    Ok(())
}

fn stage_symlink(child: &File, name: &[u8], destination: Option<&Path>) -> io::Result<()> {
    let mut buf = [0u8; libc::PATH_MAX as usize];
    // SAFETY: readlinkat with an empty name addresses the pinned symlink.
    let n = unsafe {
        libc::readlinkat(
            child.as_raw_fd(),
            c"".as_ptr(),
            buf.as_mut_ptr().cast(),
            buf.len(),
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    if n as usize == buf.len() {
        return Err(config::invalid("symlink target too long"));
    }
    let link = std::str::from_utf8(&buf[..n as usize]).map_err(|_| {
        config::invalid(format!(
            "non-UTF-8 symlink target at {}",
            String::from_utf8_lossy(name)
        ))
    })?;
    if let Some(path) = destination {
        unix_fs::symlink(link, path)?;
    }
    Ok(())
}

fn stage_special(path: &Path, stat: &Metadata) -> io::Result<()> {
    let name = CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: the terminated path names a fresh entry in the private staging tree.
    if unsafe { libc::mknod(name.as_ptr(), stat.mode(), stat.rdev()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

struct Directory {
    inode: File,
    entries: std::vec::IntoIter<OsString>,
    path: Vec<u8>,
    meta: Metadata,
}

fn account_file(bytes: u64, size: u64) -> io::Result<u64> {
    size.checked_next_multiple_of(BLOCK_SIZE_BYTES)
        .and_then(|rounded| bytes.checked_add(rounded))
        .filter(|total| *total <= MAX_IMPORT_BYTES)
        .ok_or_else(|| config::invalid("block import exceeds 1 GiB"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_budget_counts_complete_blocks_without_overflow() {
        assert_eq!(account_file(0, 1).unwrap(), BLOCK_SIZE_BYTES);
        assert_eq!(account_file(0, MAX_IMPORT_BYTES).unwrap(), MAX_IMPORT_BYTES);
        assert!(account_file(BLOCK_SIZE_BYTES, MAX_IMPORT_BYTES - 1).is_err());
        assert!(account_file(0, u64::MAX).is_err());
    }
}
