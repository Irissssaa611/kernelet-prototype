// SPDX-License-Identifier: MPL-2.0

//! The host packs the guest agent, its configuration and the bundle root into a boot initramfs.
//!
//! The agent starts as `/init` and restores ownership, timestamps and hardlinks
//! under `/rootfs` using a separate metadata file. The packer rejects entries
//! the snapshot cannot represent.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs::{self, File, Metadata, OpenOptions},
    io::{self, BufRead, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::Path,
};

use runkl_protocol::{
    memory::{MAX_GUEST_MEMORY_BYTES, MIN_GUEST_MEMORY_BYTES},
    spec::{Mount, Spec},
};
use sha2::{Digest, Sha256};

#[path = "workload_root/metadata.rs"]
mod metadata;
#[path = "workload_root/source.rs"]
mod source;
use metadata::record_metadata;
use source::RootWatch;

use crate::{
    bootstrap::{self, Archive, Inode, MAX_ARCHIVE_PATH},
    bundle::{handle_path, open_path},
    config::{absolute, array, invalid, text},
};

/// Boot input consumed by the sandbox helper, relative to the instance state directory.
pub(crate) const BOOT_INPUT: &str = "archive.cpio";

/// Releases the boot input before stopped state has to be persisted.
pub(crate) fn release(state: &Path) -> io::Result<()> {
    match fs::remove_file(state.join(BOOT_INPUT)) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

const MAX_METADATA_BYTES: usize = 32 << 20;

/// The first archived name and pinned inode for a set of hardlink aliases.
struct Hardlink {
    remaining: u64,
    file: File,
    path: Vec<u8>,
    metadata: Metadata,
}

/// Select a manager file that this backend can import into the workload root.
pub(crate) fn config_file_mount(
    mount: &serde_json::Value,
    destination: &str,
    kind: &str,
) -> io::Result<Option<Mount>> {
    // Temporary snapshot import for manager-generated configuration files.
    // This does not enable arbitrary host bind mounts or live synchronization.
    if kind == "bind"
        && matches!(
            destination,
            "/etc/resolv.conf" | "/etc/hostname" | "/etc/hosts"
        )
    {
        let source = absolute(&mount["source"])?;
        for option in array(&mount["options"])? {
            if !matches!(
                text(option)?,
                "bind"
                    | "rbind"
                    | "private"
                    | "rprivate"
                    | "ro"
                    | "rw"
                    | "nosuid"
                    | "nodev"
                    | "noexec"
            ) {
                return Err(invalid(
                    "unsupported copied configuration-file mount option",
                ));
            }
        }
        return Ok(Some(Mount {
            dest: destination.to_owned(),
            source: source.to_owned(),
            ty: kind.to_owned(),
            flags: 0,
            data: String::new(),
        }));
    }
    Ok(None)
}

/// One create-time copy of a manager configuration file, retained for hook verification.
struct ConfigFile {
    path: Vec<u8>,
    data: Vec<u8>,
    metadata: Metadata,
}

/// Captures only regular files; later host edits do not change the captured boot input.
fn copy_config_files(spec: &Spec) -> io::Result<Vec<ConfigFile>> {
    const MAX_CONFIG_FILE_BYTES: u64 = 1 << 20;
    let mut copies = BTreeMap::new();
    for mount in spec.mounts.iter().filter(|mount| mount.ty == "bind") {
        let source = open_path(
            libc::AT_FDCWD,
            OsStr::new(&mount.source),
            libc::O_PATH | libc::O_NOFOLLOW,
            libc::RESOLVE_NO_SYMLINKS,
        )?;
        let metadata = source.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_CONFIG_FILE_BYTES {
            return Err(invalid(
                "configuration-file copy requires a regular file of at most 1 MiB",
            ));
        }
        source::check_inode_flags(&source)?;
        source::check_file_xattrs(&source)?;
        let mut data = Vec::new();
        File::open(handle_path(&source))?
            .take(MAX_CONFIG_FILE_BYTES + 1)
            .read_to_end(&mut data)?;
        source::unchanged(&source, &metadata)?;
        if data.len() as u64 != metadata.len() {
            return Err(invalid("configuration file changed while copying"));
        }
        let path = format!("rootfs{}", mount.dest).into_bytes();
        copies.insert(
            path.clone(),
            ConfigFile {
                path,
                data,
                metadata,
            },
        );
    }
    Ok(copies.into_values().collect())
}

/// Identifies the source inodes and their change timestamps in traversal order.
/// The archive separately preserves the contents and guest-visible attributes.
#[derive(Default)]
struct SourceFingerprint(Sha256);

impl SourceFingerprint {
    /// Includes the path length so two different component sequences have distinct encodings.
    fn record(&mut self, name: &[u8], stat: &Metadata) {
        self.0.update((name.len() as u64).to_le_bytes());
        self.0.update(name);
        self.0.update(stat.dev().to_le_bytes());
        self.0.update(stat.ino().to_le_bytes());
        self.0.update(stat.ctime().to_le_bytes());
        self.0.update(stat.ctime_nsec().to_le_bytes());
    }
}

/// Traverses a pinned directory without crossing mounts or following child symlinks.
/// The first hardlink supplies the inode data. Later aliases refer to it in the metadata file.
fn pack_tree<W: Write>(
    archive: &mut Archive<W>,
    directory: &File,
    metadata: &mut Vec<u8>,
    mut fingerprint: Option<&mut SourceFingerprint>,
    watch: Option<&RootWatch>,
    copies: &[ConfigFile],
) -> io::Result<()> {
    struct Directory {
        inode: File,
        entries: std::vec::IntoIter<OsString>,
        path: Vec<u8>,
        meta: Metadata,
    }

    let mut links = std::collections::HashMap::<(u64, u64), Hardlink>::new();
    let mut name_budget = MAX_METADATA_BYTES;
    if let Some(watch) = watch {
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
    while let Some(dir) = stack.last_mut() {
        let Some(leaf) = dir.entries.next() else {
            let dir = stack.pop().unwrap();
            source::unchanged(&dir.inode, &dir.meta)?;
            record_metadata(metadata, &dir.path, &dir.meta, None)?;
            continue;
        };
        let directory = &dir.inode;
        let prefix = &dir.path;
        let child = open_path(
            directory.as_raw_fd(),
            &leaf,
            libc::O_PATH | libc::O_NOFOLLOW,
            libc::RESOLVE_BENEATH | libc::RESOLVE_NO_XDEV,
        )?;
        let stat = child.metadata()?;
        let mut name = prefix.to_owned();
        name.push(b'/');
        name.extend(leaf.as_bytes());
        std::str::from_utf8(&name).map_err(|_| invalid("non-UTF-8 name in rootfs"))?;
        if name.len() > MAX_ARCHIVE_PATH {
            return Err(invalid("rootfs path exceeds PATH_MAX"));
        }
        if !copies.is_empty() && name == b"rootfs/etc" && !stat.is_dir() {
            return Err(invalid(
                "configuration-file copies require a real /etc directory",
            ));
        }
        if copies.iter().any(|copy| copy.path == name) {
            if stat.is_dir() {
                return Err(invalid("configuration-file destination is a directory"));
            }
            // Omit the old inode and its metadata, including symlinks and
            // hardlink aliases. The replacement is archived exactly once below.
            continue;
        }
        source::check_inode_flags(&child)?;
        let kind = stat.mode() & libc::S_IFMT;
        if let Some(fingerprint) = fingerprint.as_mut() {
            fingerprint.record(&name, &stat);
        }
        if let Some(watch) = watch
            && matches!(kind, libc::S_IFREG | libc::S_IFDIR)
        {
            watch.add(&child)?;
        }
        if kind == libc::S_IFLNK {
            source::check_link_xattrs(&Path::new(&handle_path(directory)).join(&leaf))?;
        } else {
            source::check_file_xattrs(&child)?;
        }
        if kind != libc::S_IFDIR && stat.nlink() > 1 {
            let key = (stat.dev(), stat.ino());
            if let Some(first) = links.get_mut(&key) {
                source::unchanged(&first.file, &first.metadata)?;
                record_metadata(metadata, &name, &stat, Some(&first.path))?;
                first.remaining -= 1;
                if first.remaining == 0 {
                    links.remove(&key);
                }
                continue;
            }
            // The descriptor prevents inode reuse while later aliases are packed.
            // External aliases may never be visited. Bound pinned descriptors
            // rather than consuming the process's entire file table.
            if links.len() >= 256 {
                return Err(invalid(
                    "too many concurrently unresolved rootfs hardlinks (limit 256)",
                ));
            }
            links.insert(
                key,
                Hardlink {
                    remaining: stat.nlink() - 1,
                    file: child.try_clone()?,
                    path: name.clone(),
                    metadata: stat.clone(),
                },
            );
        }
        let mut write_entry_fn =
            |size, data: &mut dyn Read| archive.entry(&name, Inode::from(&stat), size, data);
        match kind {
            libc::S_IFREG => write_entry_fn(stat.size(), &mut File::open(handle_path(&child))?)?,
            libc::S_IFDIR => {
                write_entry_fn(0, &mut io::empty())?;
                stack.push(Directory {
                    entries: source::sorted_entries(&child, &mut name_budget)?,
                    inode: child,
                    path: name,
                    meta: stat,
                });
                continue;
            }
            libc::S_IFLNK => {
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
                    return Err(invalid("symlink target too long"));
                }
                let mut target = &buf[..n as usize];
                std::str::from_utf8(target).map_err(|_| invalid("non-UTF-8 symlink target"))?;
                write_entry_fn(n as u64, &mut target)?;
            }
            libc::S_IFCHR | libc::S_IFBLK | libc::S_IFIFO => write_entry_fn(0, &mut io::empty())?,
            _ => {
                return Err(invalid(
                    "cannot snapshot a live socket or unknown file type",
                ));
            }
        }
        source::unchanged(&child, &stat)?;
        // Restore directory times after all children and hardlinks exist.
        record_metadata(metadata, &name, &stat, None)?;
    }
    Ok(())
}

/// The boot grant and the host-side evidence retained until creation hooks finish.
pub(crate) struct BootSnapshot {
    pub(crate) memory_bytes: u64,
    root_identity: Option<[u8; 32]>,
    watch: Option<RootWatch>,
    copies: Vec<ConfigFile>,
}

/// Creates a new initramfs containing the agent, its specification and the workload root.
/// When the guest pauses for creation hooks, retain one event queue and a digest of source identity.
pub(crate) fn prepare(rootfs: &File, state: &Path, spec: &Spec) -> io::Result<BootSnapshot> {
    let destination = state.join(BOOT_INPUT);
    let copies = copy_config_files(spec)?;
    let watch = spec
        .wait_for_create_hooks
        .then(RootWatch::new)
        .transpose()?;
    let output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&destination)?;
    let result = write_archive(rootfs, output, spec, watch.as_ref(), &copies);
    match result {
        Ok((memory_bytes, root_identity)) => Ok(BootSnapshot {
            memory_bytes,
            root_identity,
            watch,
            copies,
        }),
        Err(err) => {
            let _ = fs::remove_file(destination);
            Err(err)
        }
    }
}

/// Verifies the captured inputs against the original archive and looks for intervening rootfs changes.
/// Host creation hooks run in the live host namespace and can consult paths outside this tree.
pub(crate) fn verify_after_hooks(
    rootfs: &File,
    state: &Path,
    spec: &Spec,
    snapshot: &BootSnapshot,
) -> io::Result<()> {
    let watch = snapshot
        .watch
        .as_ref()
        .ok_or_else(|| invalid("snapshot was not monitored for creation hooks"))?;
    watch.check()?;
    let mut compare = ArchiveComparison(io::BufReader::new(File::open(state.join(BOOT_INPUT))?));
    let (_, root_identity) = write_archive(rootfs, &mut compare, spec, None, &snapshot.copies)?;
    compare.finish()?;
    if root_identity != snapshot.root_identity {
        return Err(invalid(
            "creation hooks changed boot inputs; source inode identity or change time differs",
        ));
    }
    watch.check()
}

/// Compares bytes from a second traversal against the archive used to boot the guest.
struct ArchiveComparison(io::BufReader<File>);

impl Write for ArchiveComparison {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let expected = self.0.fill_buf()?;
        let n = bytes.len().min(expected.len());
        if (!bytes.is_empty() && n == 0) || bytes[..n] != expected[..n] {
            return Err(invalid(
                "creation hooks changed boot inputs; live changes require a shared filesystem backend",
            ));
        }
        self.0.consume(n);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ArchiveComparison {
    /// Checks for trailing bytes left in the original archive after traversal.
    fn finish(mut self) -> io::Result<()> {
        if !self.0.fill_buf()?.is_empty() {
            return Err(invalid(
                "creation hooks changed the length of the boot snapshot",
            ));
        }
        Ok(())
    }
}

/// Writes the complete boot archive and returns the memory grant needed during unpacking.
fn write_archive(
    rootfs: &File,
    output: impl Write,
    spec: &Spec,
    watch: Option<&RootWatch>,
    copies: &[ConfigFile],
) -> io::Result<(u64, Option<[u8; 32]>)> {
    let mut fingerprint = spec.wait_for_create_hooks.then(SourceFingerprint::default);
    source::check_root(rootfs)?;

    let mut archive = bootstrap::archive(output, spec)?;
    let mut meta = Vec::new();
    // Never unpack imported files through an /etc symlink supplied by the image.
    let missing_etc = if copies.is_empty() {
        false
    } else {
        match open_path(
            rootfs.as_raw_fd(),
            OsStr::new("etc"),
            libc::O_PATH | libc::O_DIRECTORY,
            libc::RESOLVE_BENEATH | libc::RESOLVE_NO_SYMLINKS,
        ) {
            Ok(_) => false,
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => return Err(error),
        }
    };
    pack_tree(
        &mut archive,
        rootfs,
        &mut meta,
        fingerprint.as_mut(),
        watch,
        copies,
    )?;
    if missing_etc {
        archive.blob(b"rootfs/etc", libc::S_IFDIR | 0o755, &[])?;
    }
    for copy in copies {
        archive.entry(
            &copy.path,
            Inode::from(&copy.metadata),
            copy.data.len() as u64,
            copy.data.as_slice(),
        )?;
        record_metadata(&mut meta, &copy.path, &copy.metadata, None)?;
    }
    archive.blob(b"runkl.metadata", libc::S_IFREG | 0o600, &meta)?;
    archive.blob(b"TRAILER!!!", 0, &[])?;
    // During early boot both the archive and unpacked root can be live.
    // Reserve kernel/workload headroom and round to an integral MiB grant.
    let memory_bytes = (archive.pos + archive.unpacked_bytes + (128 << 20))
        .max(MIN_GUEST_MEMORY_BYTES)
        .next_multiple_of(1 << 20);
    if memory_bytes > MAX_GUEST_MEMORY_BYTES {
        return Err(invalid(
            "initramfs and unpacked root exceed the endovisor 4 GiB guest grant limit",
        ));
    }
    archive.out.flush()?;
    Ok((
        memory_bytes,
        fingerprint.map(|digest| digest.0.finalize().into()),
    ))
}

#[cfg(test)]
mod tests {
    use std::{
        fs::FileTimes,
        time::{SystemTime, UNIX_EPOCH},
    };

    use super::*;

    fn sample_tree(root: &Path, first: &str, alias: &str) {
        fs::create_dir(root).unwrap();
        fs::write(root.join(first), b"linked file").unwrap();
        fs::write(root.join("other"), b"second file").unwrap();
        fs::hard_link(root.join(first), root.join(alias)).unwrap();
        let fixed_time = FileTimes::new().set_modified(UNIX_EPOCH);
        for path in [root.to_owned(), root.join("other"), root.join(first)] {
            File::open(path).unwrap().set_times(fixed_time).unwrap();
        }
    }

    fn archived_tree(root: &Path) -> (Vec<u8>, Vec<u8>, [u8; 32]) {
        let mut archive = Archive {
            out: Vec::new(),
            pos: 0,
            inode: 0,
            unpacked_bytes: 0,
        };
        let mut metadata = Vec::new();
        let mut fingerprint = SourceFingerprint::default();
        pack_tree(
            &mut archive,
            &File::open(root).unwrap(),
            &mut metadata,
            Some(&mut fingerprint),
            None,
            &[],
        )
        .unwrap();
        (archive.out, metadata, fingerprint.0.finalize().into())
    }

    #[test]
    fn archive_order_is_independent_of_file_and_hardlink_creation_order() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let parent =
            std::env::temp_dir().join(format!("runkl-archive-{}-{unique}", std::process::id()));
        fs::create_dir(&parent).unwrap();
        let one = parent.join("one");
        let two = parent.join("two");
        sample_tree(&one, "alpha", "zulu");
        sample_tree(&two, "zulu", "alpha");
        let (bytes, metadata, source) = archived_tree(&one);
        let (reordered, aliased, copied_source) = archived_tree(&two);
        fs::remove_dir_all(parent).unwrap();
        assert_eq!(bytes, reordered);
        assert_eq!(metadata, aliased);
        assert_ne!(source, copied_source);
    }
}
