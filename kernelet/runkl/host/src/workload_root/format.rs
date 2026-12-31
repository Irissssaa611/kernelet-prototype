// SPDX-License-Identifier: MPL-2.0

//! Size and populate sparse ext2 images from private staging trees.

use std::{
    fs::File,
    io,
    os::fd::AsRawFd,
    path::Path,
    process::{Command, Stdio},
};

use super::{BLOCK_SIZE_BYTES, stage};
use crate::bundle;

const MIB: u64 = 1 << 20;
// Budget two blocks per name for directory growth, long symlinks and inode
// bookkeeping. Hardlink aliases use the same conservative allowance.
const ENTRY_OVERHEAD_BYTES: u64 = 2 * BLOCK_SIZE_BYTES;
// Allow small workloads to create thousands of files even on a tiny root.
// These are sizing estimates. ext2 metadata also consumes some of the space.
const WRITABLE_RESERVE_BYTES: u64 = 64 * MIB;
const SPARE_INODES: u64 = 4096;

fn disk_size(tree: &stage::Tree) -> u64 {
    (tree.bytes + tree.entries * ENTRY_OVERHEAD_BYTES + WRITABLE_RESERVE_BYTES)
        .next_multiple_of(MIB)
}

/// Size the sparse disk from rounded file data, directory and inode space,
/// and a writable reserve.
/// The disk size does not contribute to the boot grant.
pub(super) fn populate(state: &Path, disk: &File, tree: &stage::Tree) -> io::Result<()> {
    let bytes = disk_size(tree);
    disk.set_len(bytes)?;
    // The state path names a pinned directory via /proc/self/fd. Enter it before exec.
    let mut command = Command::new("/usr/sbin/mke2fs");
    crate::proxy::inherit(
        &mut command,
        vec![disk.as_raw_fd()],
        crate::proxy::HostSession::Inherit,
    );
    let output = command
        .env_clear()
        .current_dir(state)
        .args([
            "-q",
            "-F",
            "-t",
            "ext2",
            "-b",
            &BLOCK_SIZE_BYTES.to_string(),
            "-I",
            "256",
            "-O",
            "none,filetype,sparse_super,large_file",
            "-m",
            "0",
            "-N",
        ])
        .arg((tree.entries + SPARE_INODES).to_string())
        .args(["-d", "stage"])
        .arg(bundle::handle_path(disk))
        .stdin(Stdio::null())
        .output()
        .map_err(|e| io::Error::other(format!("run /usr/sbin/mke2fs: {e}")))?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "format workload disk: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}
