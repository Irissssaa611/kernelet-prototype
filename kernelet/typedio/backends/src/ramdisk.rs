// SPDX-License-Identifier: MPL-2.0
//! Volatile test disk. The sole submission queue serializes reads, writes and flush.
use alloc::vec::Vec;

use typed_io::{
    Access, KletBuf, abi,
    host::{AcceptedRequest, Attachment, Backend, Mutex},
};
use typed_io_protocols::block::*;

pub const DEVICE_RAMDISK: u32 = 3;
pub struct RamDisk {
    bytes: Mutex<Vec<u8>>,
    read_only: bool,
}
impl RamDisk {
    pub fn attachment(id: u32, flags: u32, size: u64) -> Result<Attachment, i32> {
        if flags & !1 != 0
            || size == 0
            || !size.is_multiple_of(SECTOR_SIZE as u64)
            || size > 1024 * 1024 * 1024
        {
            return Err(abi::EINVAL);
        }
        let size = usize::try_from(size).map_err(|_| abi::EINVAL)?;
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(size).map_err(|_| abi::ENOMEM)?;
        bytes.resize(size, 0);
        let read_only = flags & 1 != 0;
        let backend = Self {
            bytes: Mutex::new(bytes).map_err(|e| e.errno())?,
            read_only,
        };
        Attachment::new::<BlockProtocol, _>(
            id,
            backend,
            BlockConfig {
                capacity_sectors: size as u64 / SECTOR_SIZE as u64,
                logical_block_size: SECTOR_SIZE as u32,
                max_segments: MAX_SEGMENTS as u32,
                max_request_bytes: MAX_REQUEST_BYTES,
                read_only,
                flush_supported: true,
            },
            1,
        )
    }
    fn range<A: Access>(
        sector: Sector,
        buffers: &[KletBuf<A>],
        size: usize,
    ) -> Result<core::ops::Range<usize>, BlockStatus> {
        if buffers.is_empty() || buffers.len() > MAX_SEGMENTS {
            return Err(BlockStatus::Invalid);
        }
        let start = sector.byte_offset().ok_or(BlockStatus::OutOfRange)?;
        let mut len = 0usize;
        for b in buffers {
            if b.len() % SECTOR_SIZE != 0 {
                return Err(BlockStatus::Invalid);
            }
            len = len.checked_add(b.len()).ok_or(BlockStatus::OutOfRange)?;
        }
        if len > MAX_REQUEST_BYTES as usize {
            return Err(BlockStatus::Invalid);
        }
        let end = start.checked_add(len).ok_or(BlockStatus::OutOfRange)?;
        if end > size {
            return Err(BlockStatus::OutOfRange);
        }
        Ok(start..end)
    }
    fn execute(&self, request: &BlockRequest) -> Result<(), BlockStatus> {
        match request {
            BlockRequest::Read { sector, buffers } => {
                let disk = self.bytes.lock();
                let mut start = Self::range(*sector, buffers, disk.len())?.start;
                for b in buffers.iter() {
                    b.write_bytes(0, &disk[start..start + b.len()])
                        .map_err(|_| BlockStatus::IoError)?;
                    start += b.len();
                }
            }
            BlockRequest::Write { sector, buffers } => {
                if self.read_only {
                    return Err(BlockStatus::ReadOnly);
                }
                let mut disk = self.bytes.lock();
                let mut start = Self::range(*sector, buffers, disk.len())?.start;
                for b in buffers.iter() {
                    b.read_bytes(0, &mut disk[start..start + b.len()])
                        .map_err(|_| BlockStatus::IoError)?;
                    start += b.len();
                }
            }
            BlockRequest::Flush => (), // Volatile test storage: all earlier copies have ended.
        }
        Ok(())
    }
}
impl Backend<BlockProtocol> for RamDisk {
    fn handle(&self, request: AcceptedRequest<BlockProtocol>) {
        let status = self
            .execute(request.message())
            .err()
            .unwrap_or(BlockStatus::Success);
        request.finish(BlockReply { status });
    }
}
