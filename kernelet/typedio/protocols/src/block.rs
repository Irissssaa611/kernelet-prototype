// SPDX-License-Identifier: MPL-2.0

//! Block protocol with one queue per attachment.
//! Buffers are returned before completion.
//! Reads and writes may complete in any order.
//! `Flush` waits for all earlier writes and holds later requests until it completes.

use typed_io::{BoundedVec, KletBuf, Message, Protocol, Readable, Writable};
pub const BLOCK_PROTOCOL_ID: u64 = 0x0042_4c4f_434b;
pub use typed_io::abi::{
    BLOCK_MAX_REQUEST_BYTES as MAX_REQUEST_BYTES, BLOCK_MAX_SEGMENTS as MAX_SEGMENTS,
    BLOCK_SECTOR_SIZE as SECTOR_SIZE,
};
#[derive(Clone, Copy, Message)]
pub struct BlockConfig {
    pub capacity_sectors: u64,
    /// Preferred target alignment; validity requires only 512-byte sector alignment.
    pub logical_block_size: u32,
    pub max_segments: u32,
    pub max_request_bytes: u32,
    pub read_only: bool,
    pub flush_supported: bool,
}

#[derive(Clone, Copy, Message)]
pub struct Sector(pub u64);
impl Sector {
    pub fn byte_offset(self) -> Option<usize> {
        usize::try_from(self.0.checked_mul(SECTOR_SIZE as u64)?).ok()
    }
}

#[derive(Message)]
pub enum BlockRequest {
    Read {
        sector: Sector,
        buffers: BoundedVec<KletBuf<Writable>, MAX_SEGMENTS>,
    },
    Write {
        sector: Sector,
        buffers: BoundedVec<KletBuf<Readable>, MAX_SEGMENTS>,
    },
    Flush,
}

#[derive(Clone, Copy, Debug, Eq, Message, PartialEq)]
pub enum BlockStatus {
    Success,
    IoError,
    OutOfRange,
    Invalid,
    ReadOnly,
    Unsupported,
    NoSpace,
}

#[derive(Message)]
pub struct BlockReply {
    pub status: BlockStatus,
}

pub struct BlockProtocol;
impl Protocol for BlockProtocol {
    type Config = BlockConfig;
    type Request = BlockRequest;
    type Reply = BlockReply;
    const ID: u64 = BLOCK_PROTOCOL_ID;
}

const _: () = {
    assert!(core::mem::size_of::<<BlockConfig as Message>::Wire>() <= typed_io::abi::MAX_WIRE_SIZE);
    assert!(
        core::mem::size_of::<<BlockRequest as Message>::Wire>() <= typed_io::abi::MAX_WIRE_SIZE
    );
    assert!(core::mem::size_of::<<BlockReply as Message>::Wire>() <= typed_io::abi::MAX_WIRE_SIZE);
};
