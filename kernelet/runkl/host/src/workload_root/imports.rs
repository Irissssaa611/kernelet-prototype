// SPDX-License-Identifier: MPL-2.0

//! Capture the supported manager files and stage a separate disk for each task.

use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{File, Metadata},
    io::{self, Read, Write},
    path::Path,
};

use runkl_protocol::spec::{self, Mount, Spec};

use super::{source, stage};
use crate::{bundle, config};

/// Select a manager file that this backend can import into the workload root.
pub(crate) fn config_file_mount(
    mount: &serde_json::Value,
    destination: &str,
    kind: &str,
) -> io::Result<Option<Mount>> {
    if kind == "bind" && spec::import_name(destination).is_some() {
        let source = config::absolute(&mount["source"])?;
        let mut flags = 0;
        for option in config::array(&mount["options"])? {
            match config::text(option)? {
                "bind" | "rbind" | "private" | "rprivate" => (),
                "ro" => flags |= libc::MS_RDONLY,
                "rw" => flags &= !libc::MS_RDONLY,
                "nosuid" => flags |= libc::MS_NOSUID,
                "nodev" => flags |= libc::MS_NODEV,
                "noexec" => flags |= libc::MS_NOEXEC,
                _ => return Err(config::invalid("unsupported block import option")),
            }
        }
        return Ok(Some(Mount {
            dest: destination.to_owned(),
            source: source.to_owned(),
            ty: kind.to_owned(),
            flags,
            data: String::new(),
        }));
    }
    Ok(None)
}

/// One regular file imported independently of any image symlink or hardlink.
pub(super) struct ConfigFile {
    name: String,
    data: Vec<u8>,
    metadata: Metadata,
}

/// Captures regular files for the task-local import disk.
pub(super) fn capture(spec: &Spec) -> io::Result<Vec<ConfigFile>> {
    const MAX_CONFIG_FILE_BYTES: u64 = 1 << 20;
    let mut copies = BTreeMap::new();
    for mount in spec.mounts.iter().filter(|mount| mount.ty == "bind") {
        let source = bundle::open_path(
            libc::AT_FDCWD,
            OsStr::new(&mount.source),
            libc::O_PATH | libc::O_NOFOLLOW,
            libc::RESOLVE_NO_SYMLINKS,
        )?;
        let metadata = source.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_CONFIG_FILE_BYTES {
            return Err(config::invalid(
                "configuration-file copy requires a regular file of at most 1 MiB",
            ));
        }
        source::check_inode_flags(&source)?;
        source::check_file_xattrs(&source)?;
        let mut data = Vec::new();
        File::open(bundle::handle_path(&source))?
            .take(MAX_CONFIG_FILE_BYTES + 1)
            .read_to_end(&mut data)?;
        source::unchanged(&source, &metadata)?;
        if data.len() as u64 != metadata.len() {
            return Err(config::invalid("configuration file changed while copying"));
        }
        let name = spec::import_name(&mount.dest)
            .ok_or_else(|| config::invalid("invalid import destination"))?;
        if copies.contains_key(name)
            || spec.mounts.iter().any(|m| {
                !matches!(m.ty.as_str(), "bind" | "mqueue")
                    && Path::new(&mount.dest).starts_with(&m.dest)
            })
        {
            return Err(config::invalid(
                "duplicate or covered configuration-file import",
            ));
        }
        copies.insert(
            name,
            ConfigFile {
                name: name.to_owned(),
                data,
                metadata,
            },
        );
    }
    Ok(copies.into_values().collect())
}

/// Refresh manager files on a task-local disk without touching an existing root.
pub(super) fn stage(stage: &Path, copies: &[ConfigFile]) -> io::Result<stage::Tree> {
    let mut tree = stage::Tree::default();
    for copy in copies {
        let path = stage.join(&copy.name);
        File::create_new(&path)?.write_all(&copy.data)?;
        stage::attributes(&path, &copy.metadata)?;
        tree.bytes += (copy.data.len() as u64).next_multiple_of(super::BLOCK_SIZE_BYTES);
        tree.entries += 1;
    }
    Ok(tree)
}
