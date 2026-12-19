# Block Protocol

Both sides implement the [common protocol traits](common.md) for the types below.
The [block driver](../drivers/block.md) translates between kernel BIOs and these messages.

## Configuration

```rust
/// Groups the block device's configuration, request, and reply types.
pub struct BlockProtocol;

impl Protocol for BlockProtocol {
    type Config = BlockConfig;
    type Request = BlockRequest;
    type Reply = BlockReply;
    const ID: ProtocolId = BLOCK_PROTOCOL_ID;
}

/// Protocol identifier for block devices.
pub const BLOCK_PROTOCOL_ID: ProtocolId = ProtocolId(1);

/// Static properties of an attached block device.
#[derive(Message)]
pub struct BlockConfig {
    /// Number of 512-byte sectors in the authorized extent.
    pub capacity: u64,

    /// Required transfer unit in bytes (typically 512).
    pub block_size: u32,

    /// Maximum number of buffer segments per request.
    pub max_segments: u32,

    /// Maximum bytes per segment.
    pub max_segment_bytes: u32,

    /// Inclusive byte cap across all segments of one read or write.
    /// Require positive limits, max_segments <= MAX_SEGMENTS and a
    /// positive block_size divisible by 512. Require a positive capacity
    /// in whole logical blocks and room for at least one logical block
    /// under both byte limits. Validate at attachment creation.
    pub max_transfer_bytes: u32,

    /// Whether all writes are rejected by the attachment.
    pub read_only: bool,
}
```

## Operations and results

```rust
/// Proposed initial schema bound shared by both builds. Runtime limits may be lower.
pub const MAX_SEGMENTS: usize = 128;

/// A block operation within an attached device's authorized sector range.
///
/// Check the transfer against Device::config before submission. Use a
/// nonempty list within both segment limits. Align the starting byte and
/// total length to block_size and keep the entire operation within
/// capacity. Check every slice against its mapping, the inclusive byte
/// cap and the checked sum. At admission return OutOfRange for empty,
/// misaligned, overflowing or oversized transfers, ReadOnly for forbidden
/// writes and InvalidDirection for incompatible host access. Only the
/// host adds the authorized base sector, once. No data accompanies Flush.
#[derive(Message)]
pub enum BlockRequest {
    /// Reads sectors into host-writable buffers.
    Read {
        /// Starting 512-byte sector relative to the authorized base.  Must be within `[0, capacity)`.
        sector: u64,

        /// Destination buffers.  The host writes data into these.
        /// Number of segments must not exceed `max_segments`.
        /// Each segment's length must be a multiple of `block_size`
        /// and must not exceed `max_segment_bytes`.
        buffers: BoundedVec<Slice<Arc<DmaStream>>, MAX_SEGMENTS>,
    },

    /// Writes bytes from host-readable buffers.
    ///
    /// Reject writes to read-only attachments. Synchronize each buffer to the
    /// device before submission.
    Write {
        /// Starting 512-byte sector relative to the authorized base.
        sector: u64,
        /// Source ranges subject to the same segment limits as Read.
        buffers: BoundedVec<Slice<Arc<DmaStream>>, MAX_SEGMENTS>,
    },

    /// Persists preceding successful writes in this queue. Earlier write
    /// failures retain their own status. Missing FLUSH rejects admission
    /// with UnsupportedFeature. Writable disks require FLUSH at open.
    /// Success requires confirmation of persistence from the target.
    /// Negotiate FLUSH at open. Later writes wait for the barrier to finish.
    Flush,
}

/// Published only after every buffer access has ended.
///
/// After local enqueue, report BioStatus::Complete only for Success
/// after any required read synchronization and copy-back. Report IoError
/// for a failed copy, device failure or outer RequestError. Complete once.
#[derive(Message)]
pub struct BlockReply {
    /// Target status after host accesses and host bounce copy-back.
    /// Frontend synchronization and BIO copy-back still follow a successful read.
    pub status: BlockStatus,
}

/// Completion status of a block operation.
#[derive(Message)]
pub enum BlockStatus {
    /// The operation completed successfully.
    Success,
    /// Target or copy failure. A failed read leaves its destination unspecified.
    IoError,
}
```
