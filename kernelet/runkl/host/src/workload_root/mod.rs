// SPDX-License-Identifier: MPL-2.0

//! Import a pinned OCI tree into a private ext2 image for TypedIO Block.
//! Only trusted bootstrap files enter the initramfs.

mod format;
mod imports;
mod snapshot;
mod source;
mod stage;

use std::{
    fs::{self, File, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

use runkl_protocol::{
    memory::{MAX_GUEST_MEMORY_BYTES, MIN_GUEST_MEMORY_BYTES},
    spec::Spec,
};

use self::source::RootWatch;
pub(crate) use self::{
    imports::config_file_mount,
    snapshot::{Attempt, Publication},
};
use crate::{bootstrap, config};

const BLOCK_SIZE_BYTES: u64 = 4096;

/// Boot input consumed by the sandbox helper, relative to the instance state directory.
pub(crate) const BOOT_INPUT: &str = "bootstrap.cpio";
const DISK: &str = "root.ext2";

pub(crate) fn release(state: &Path) -> io::Result<()> {
    for name in [DISK, BOOT_INPUT, "imports.ext2"] {
        match fs::remove_file(state.join(name)) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => (),
        }
    }
    Ok(())
}

/// Keep the source watch through the host hook boundary.
/// The guest may already have changed the disk by then,
/// so verification only reads the original tree.
pub(crate) struct PreparedRoot {
    pub(crate) memory_bytes: u64,
    snapshot: snapshot::Snapshot,
    identity: Option<[u8; 32]>,
    watch: Option<RootWatch>,
}

impl PreparedRoot {
    pub(crate) fn disk(&self) -> &File {
        self.snapshot.file()
    }

    pub(crate) fn publication_directory(&self) -> Option<&File> {
        self.snapshot.publication_directory()
    }

    pub(crate) fn verify_after_hooks(&self, rootfs: &File) -> io::Result<()> {
        let watch = self
            .watch
            .as_ref()
            .ok_or_else(|| config::invalid("missing root watch"))?;
        watch.check()?;
        let tree = stage::walk(rootfs, None, stage::Monitor::Recheck)?;
        if tree.identity != self.identity {
            return Err(config::invalid("creation hooks changed boot inputs"));
        }
        watch.check()
    }
}

fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

pub(crate) fn prepare(
    rootfs: &File,
    state: &Path,
    spec: &Spec,
    id: &str,
    cfg: &serde_json::Value,
) -> io::Result<PreparedRoot> {
    source::check_root(rootfs)?;
    let snapshot = snapshot::Snapshot::open(id, cfg, state)?;
    let copies = imports::capture(spec)?;
    let watch = spec
        .wait_for_create_hooks
        .then(RootWatch::new)
        .transpose()?;
    let stage = state.join("stage");
    fs::create_dir(&stage)?;
    let result = (|| {
        let tree = if snapshot.is_fresh() || watch.is_some() {
            stage::walk(
                rootfs,
                snapshot.is_fresh().then_some(stage.as_path()),
                watch
                    .as_ref()
                    .map_or(stage::Monitor::Unmonitored, stage::Monitor::Capture),
            )?
        } else {
            stage::Tree::default()
        };
        if snapshot.is_fresh() {
            format::populate(state, snapshot.file(), &tree)?;
        }
        if !copies.is_empty() {
            fs::remove_dir_all(&stage)?;
            fs::create_dir(&stage)?;
            let files = imports::stage(&stage, &copies)?;
            format::populate(state, &private_file(&state.join("imports.ext2"))?, &files)?;
        }
        let boot = bootstrap::write(private_file(&state.join(BOOT_INPUT))?, spec)?;
        let memory_bytes = (boot + (128 << 20))
            .max(MIN_GUEST_MEMORY_BYTES)
            .next_multiple_of(1 << 20);
        if memory_bytes > MAX_GUEST_MEMORY_BYTES {
            return Err(config::invalid(
                "bootstrap exceeds the endovisor guest grant limit",
            ));
        }
        Ok(PreparedRoot {
            memory_bytes,
            snapshot,
            identity: tree.identity,
            watch,
        })
    })();
    let removed = fs::remove_dir_all(stage);
    let prepared = result?;
    removed?;
    Ok(prepared)
}
