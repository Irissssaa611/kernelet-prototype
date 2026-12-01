// SPDX-License-Identifier: MPL-2.0

//! Unpacks the root filesystem snapshot supplied by the kernelet host.

use alloc::io::Cursor;

use cpio_decoder::CpioDecoder;

use self::gzip::{GZIP_SIGNATURE, GzipReader};
use super::{ensure_dev_console, unpack_to_rootfs};
use crate::{fs::vfs::path::PathResolver, prelude::*};

#[path = "gzip.rs"]
mod gzip;

/// Unpacks the boot initramfs into the bootstrap root filesystem.
///
/// Returns successfully without changing the filesystem when no initramfs was supplied.
pub(crate) fn init_in_first_kthread(path_resolver: &PathResolver) -> Result<()> {
    let Some(initramfs_buf) = ostd::boot::boot_info().initramfs else {
        return Ok(());
    };

    if initramfs_buf.starts_with(&GZIP_SIGNATURE) {
        info!("unpacking gzip-compressed initramfs");
        let mut reader = GzipReader::new(initramfs_buf)
            .map_err(|_| errno!(EINVAL, "invalid gzip header in initramfs"))?;
        unpack_to_rootfs(CpioDecoder::new(&mut reader), path_resolver)?;
        reader
            .finish()
            .map_err(|_| errno!(EINVAL, "invalid or truncated gzip member"))?;
    } else {
        info!("unpacking uncompressed initramfs");
        unpack_to_rootfs(CpioDecoder::new(Cursor::new(initramfs_buf)), path_resolver)?;
    }

    ensure_dev_console(path_resolver)?;

    info!("initramfs is ready");
    Ok(())
}
