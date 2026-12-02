#!/usr/bin/env -S cargo -Zscript test --manifest-path
---
[package]
edition = "2024"

[dependencies]
crc32fast = { version = "1.4", default-features = false }
miniz_oxide = { version = "0.8.9", default-features = false, features = ["with-alloc"] }
---
// SPDX-License-Identifier: MPL-2.0

#![feature(alloc_io)]

extern crate alloc;

use alloc::io::{self, Read};

use gzip::GzipReader;

#[path = "../asterinas/gzip.rs"]
mod gzip;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gzip_with_optional_fields() {
        // FEXTRA holds two bytes, followed by FNAME, FCOMMENT and a
        // non-compressed DEFLATE block containing "ok".
        let archive = b"\x1f\x8b\x08\x1c\0\0\0\0\0\x03\x02\x00xyfile\0comment\0\x01\x02\0\xfd\xffok\x47\xdd\xdc\x79\x02\0\0\0";
        let mut output = [0u8; 2];
        GzipReader::new(archive)
            .unwrap()
            .read_exact(&mut output)
            .unwrap();
        assert_eq!(&output, b"ok");
    }

    #[test]
    fn gzip_with_truncated_extra() {
        let archive = b"\x1f\x8b\x08\x04\0\0\0\0\0\x03\x02\0x";
        let error = GzipReader::new(archive).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn gzip_rejects_corrupt_trailers_after_valid_cpio() {
        // Form an empty newc archive with a valid TRAILER!!! entry.
        let mut cpio = Vec::from(b"070701".as_slice());
        for field in [0u32, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 11, 0] {
            cpio.extend_from_slice(alloc::format!("{field:08x}").as_bytes());
        }
        cpio.extend_from_slice(b"TRAILER!!!\0");
        cpio.resize(cpio.len().next_multiple_of(4), 0);
        let cpio_len = cpio.len();

        // A final uncompressed DEFLATE block also carries padding beyond
        // the CPIO trailer; finish() must include it in the checksum.
        cpio.resize(512, 0);
        let size = cpio.len() as u16;
        let mut archive = Vec::from(b"\x1f\x8b\x08\0\0\0\0\0\0\x03\x01".as_slice());
        archive.extend_from_slice(&size.to_le_bytes());
        archive.extend_from_slice(&(!size).to_le_bytes());
        archive.extend_from_slice(&cpio);
        let trailer_at = archive.len();
        archive.extend_from_slice(&crc32fast::hash(&cpio).to_le_bytes());
        archive.extend_from_slice(&(size as u32).to_le_bytes());

        let check = |archive: &[u8]| {
            let mut gzip = GzipReader::new(archive).unwrap();
            let mut through_trailer = vec![0; cpio_len];
            gzip.read_exact(&mut through_trailer)?;
            assert_eq!(through_trailer, cpio[..cpio_len]);
            gzip.finish()
        };
        check(&archive).unwrap();
        assert!(check(&archive[..trailer_at]).is_err());
        archive[trailer_at] ^= 1;
        assert!(check(&archive).is_err());
    }
}
