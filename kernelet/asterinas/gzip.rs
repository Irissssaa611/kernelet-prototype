// SPDX-License-Identifier: MPL-2.0

//! Streaming validation of a gzip-compressed boot archive.

use alloc::{
    boxed::Box,
    io::{self, Read},
};

use miniz_oxide::{
    DataFormat, MZFlush, MZStatus,
    inflate::stream::{self, InflateState},
};

pub(super) const GZIP_SIGNATURE: [u8; 2] = [0x1f, 0x8b];

/// A streaming gzip decompressor over an in-memory compressed buffer.
pub(super) struct GzipReader<'a> {
    // The DEFLATE body not yet consumed, shrinking as it is read.
    deflate_body: &'a [u8],
    state: Box<InflateState>,
    checksum: crc32fast::Hasher,
    output_size: u32,
    done: bool,
}

impl<'a> GzipReader<'a> {
    /// Creates a decompressor, parsing and skipping the gzip header of `buf`.
    pub(super) fn new(buf: &'a [u8]) -> io::Result<Self> {
        Ok(Self {
            deflate_body: strip_gzip_header(buf).ok_or(io::ErrorKind::InvalidData)?,
            state: InflateState::new_boxed(DataFormat::Raw),
            checksum: crc32fast::Hasher::new(),
            output_size: 0,
            done: false,
        })
    }

    // CPIO can end before the DEFLATE stream. Consume any remaining padding
    // so every successful extraction has also validated the gzip trailer.
    pub(super) fn finish(mut self) -> io::Result<()> {
        let mut scratch = [0; 512];
        while !self.done {
            self.read(&mut scratch)?;
        }
        Ok(())
    }
}

impl Read for GzipReader<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }

        while !self.done {
            let result = stream::inflate(&mut self.state, self.deflate_body, out, MZFlush::None);
            self.deflate_body = &self.deflate_body[result.bytes_consumed..];
            self.checksum.update(&out[..result.bytes_written]);
            self.output_size = self.output_size.wrapping_add(result.bytes_written as u32);
            match result.status {
                Ok(MZStatus::StreamEnd) => {
                    let trailer = self
                        .deflate_body
                        .first_chunk::<8>()
                        .ok_or(io::ErrorKind::UnexpectedEof)?;
                    if trailer[..4] != self.checksum.clone().finalize().to_le_bytes()
                        || trailer[4..] != self.output_size.to_le_bytes()
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "gzip checksum or size mismatch",
                        ));
                    }
                    self.done = true;
                }
                Ok(_) => {}
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "gzip decompression failed",
                    ));
                }
            }
            if result.bytes_written > 0 {
                return Ok(result.bytes_written);
            }
            if !self.done && result.bytes_consumed == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
        }

        Ok(0)
    }
}

/// Returns the bytes following a complete DEFLATE gzip header.
fn strip_gzip_header(buf: &[u8]) -> Option<&[u8]> {
    // RFC 1952 section 2.3.1.
    const FIXED_HEADER_LEN: usize = 10;
    const DEFLATE: u8 = 8;
    const RESERVED_FLAGS: u8 = 0xe0;
    const FHCRC: u8 = 0x02;
    const FEXTRA: u8 = 0x04;
    const FNAME: u8 = 0x08;
    const FCOMMENT: u8 = 0x10;

    let (header, mut body) = buf.split_at_checked(FIXED_HEADER_LEN)?;
    let flags = header[3];
    if !header.starts_with(&GZIP_SIGNATURE) || header[2] != DEFLATE || flags & RESERVED_FLAGS != 0 {
        return None;
    }
    if flags & FEXTRA != 0 {
        let (size, tail) = body.split_first_chunk::<2>()?;
        body = tail.get(usize::from(u16::from_le_bytes(*size))..)?;
    }
    for field in [FNAME, FCOMMENT] {
        if flags & field != 0 {
            let terminator = body.iter().position(|&b| b == 0)?;
            body = &body[terminator + 1..];
        }
    }
    if flags & FHCRC != 0 {
        let (expected_crc, tail) = body.split_first_chunk::<2>()?;
        let header_len = buf.len() - body.len();
        if crc32fast::hash(&buf[..header_len]) as u16 != u16::from_le_bytes(*expected_crc) {
            return None;
        }
        body = tail;
    }
    Some(body)
}
