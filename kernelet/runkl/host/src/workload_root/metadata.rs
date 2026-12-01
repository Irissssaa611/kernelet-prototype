// SPDX-License-Identifier: MPL-2.0

//! Encode metadata that the Asterinas newc extractor cannot restore.

use std::{fs::Metadata, io, os::unix::fs::MetadataExt};

use runkl_protocol::spec::RootEntry;

use super::{MAX_ARCHIVE_PATH, MAX_METADATA_BYTES, invalid};

/// Appends one JSON record for the agent to restore inode metadata or a hardlink alias.
pub(super) fn record_metadata(
    buf: &mut Vec<u8>,
    name: &[u8],
    meta: &Metadata,
    link: Option<&[u8]>,
) -> io::Result<()> {
    if name.len() > MAX_ARCHIVE_PATH
        || link.is_some_and(|p| p.len() > MAX_ARCHIVE_PATH)
        || meta.mtime() < 0
    {
        return Err(invalid("unrepresentable rootfs path or timestamp"));
    }
    let path = |bytes: &[u8]| {
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| invalid("non-UTF-8 rootfs path"))
    };
    serde_json::to_writer(
        &mut *buf,
        &RootEntry {
            path: path(name)?,
            hardlink: link.map(path).transpose()?,
            mode: meta.mode(),
            uid: meta.uid(),
            gid: meta.gid(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        },
    )?;
    buf.push(b'\n');
    if buf.len() > MAX_METADATA_BYTES {
        return Err(invalid("root metadata exceeds 32 MiB"));
    }
    Ok(())
}
