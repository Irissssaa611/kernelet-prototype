// SPDX-License-Identifier: MPL-2.0

//! Detach the devtmpfs-managed console before the agent binds the workload PTY.

use std::{
    fs::{self, Metadata},
    io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
};

/// A bind over the managed console can disappear when Asterinas revalidates its dentry.
/// Removing that node lets the ordinary terminal setup create a stable regular-file target.
pub(super) fn detach(console: &Path, metadata: Option<Metadata>) -> io::Result<Option<Metadata>> {
    if metadata
        .as_ref()
        .is_some_and(|meta| meta.file_type().is_char_device() && meta.rdev() == libc::makedev(5, 1))
    {
        fs::remove_file(console)?;
        return Ok(None);
    }
    Ok(metadata)
}
