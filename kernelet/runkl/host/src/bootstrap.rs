// SPDX-License-Identifier: MPL-2.0

//! The agent, its specification and bootstrap device entries in the boot archive.

use std::{
    env,
    fs::File,
    io::{self, Read, Write},
};

use runkl_protocol::spec::{MAX_SPEC_BYTES, Spec};

use crate::config::invalid;

const MAX_ARCHIVE_BYTES: u64 = 1 << 30;
const GUEST_PAGE_BYTES: u64 = 4096;
// Allow two additional guest pages per entry for VFS and file-cache bookkeeping.
const ENTRY_OVERHEAD_BYTES: u64 = 2 * GUEST_PAGE_BYTES;

/// Host inode attributes represented in a newc entry header.
#[derive(Default)]
struct Inode {
    mode: u32,
    rdev: u64,
}

/// A streaming newc writer that tracks its offset and assigns archive-local inode numbers.
struct Archive<W> {
    out: W,
    pos: u64,
    inode: u32,
    unpacked_bytes: u64,
}

impl<W: Write> Archive<W> {
    /// Appends bytes and enforces the endovisor's limit on the entire initramfs.
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.pos + bytes.len() as u64 > MAX_ARCHIVE_BYTES {
            return Err(invalid("initramfs exceeds the endovisor 1 GiB limit"));
        }
        self.out.write_all(bytes)?;
        self.pos += bytes.len() as u64;
        Ok(())
    }

    /// Pads the current output offset to a four-byte newc boundary.
    fn align(&mut self) -> io::Result<()> {
        self.write(&[0; 3][..((4 - self.pos % 4) % 4) as usize])
    }

    /// Emits a newc header, its NUL-terminated name and exactly `size` bytes from the reader.
    fn entry(
        &mut self,
        name: &[u8],
        attributes: Inode,
        size: u64,
        mut file: impl Read,
    ) -> io::Result<()> {
        if name.contains(&0) || name.len() >= libc::PATH_MAX as usize || size > u32::MAX as u64 {
            return Err(invalid("unrepresentable initramfs entry"));
        }
        self.inode += 1;
        // The guest allocates whole pages of file data and per-entry VFS metadata.
        self.unpacked_bytes += size.next_multiple_of(GUEST_PAGE_BYTES) + ENTRY_OVERHEAD_BYTES;
        let fields = [
            // Field order follows Documentation/driver-api/early-userspace/buffer-format.rst.
            self.inode,
            attributes.mode,
            0, // c_uid
            0, // c_gid
            1, // c_nlink
            0, // c_mtime
            size as u32,
            0, // c_devmajor
            0, // c_devminor
            libc::major(attributes.rdev),
            libc::minor(attributes.rdev),
            name.len() as u32 + 1,
            0, // c_chksum
        ];
        let mut header = String::from("070701");
        for n in fields {
            use std::fmt::Write;
            write!(header, "{n:08x}").unwrap();
        }
        self.write(header.as_bytes())?;
        self.write(name)?;
        self.write(&[0])?;
        self.align()?;
        let mut left = size;
        let mut buf = [0; 65536];
        while left > 0 {
            let take = buf.len().min(left as usize);
            file.read_exact(&mut buf[..take])?;
            self.write(&buf[..take])?;
            left -= take as u64;
        }
        self.align()
    }

    /// Adds a runtime-supplied entry with the given mode and in-memory contents.
    fn blob(&mut self, name: &[u8], mode: u32, bytes: &[u8]) -> io::Result<()> {
        self.entry(
            name,
            Inode {
                mode,
                ..Default::default()
            },
            bytes.len() as u64,
            bytes,
        )
    }
}

/// Writes the complete PID 1 bootstrap and returns its estimated peak memory use.
pub(crate) fn write(output: File, spec: &Spec) -> io::Result<u64> {
    let spec = serde_json::to_vec(spec)?;
    if spec.len() > MAX_SPEC_BYTES {
        return Err(invalid("guest configuration exceeds size limit"));
    }
    let agent = File::open(
        env::var_os("RUNKL_AGENT").unwrap_or_else(|| "/usr/libexec/runkl/runkl-agent".into()),
    )?;
    let mut archive = Archive {
        out: io::BufWriter::new(output),
        pos: 0,
        inode: 0,
        unpacked_bytes: 0,
    };
    for name in [b"dev".as_slice(), b"run", b"rootfs", b"disk"] {
        archive.blob(name, libc::S_IFDIR | 0o755, &[])?;
    }
    archive.entry(
        b"dev/console",
        Inode {
            mode: libc::S_IFCHR | 0o600,
            rdev: libc::makedev(5, 1),
        },
        0,
        io::empty(),
    )?;
    archive.entry(
        b"init",
        Inode {
            mode: libc::S_IFREG | 0o700,
            ..Default::default()
        },
        agent.metadata()?.len(),
        agent,
    )?;
    archive.blob(b"runkl.spec", libc::S_IFREG | 0o600, &spec)?;

    archive.blob(b"TRAILER!!!", 0, &[])?;
    archive.out.flush()?;
    Ok(archive.pos + archive.unpacked_bytes)
}
