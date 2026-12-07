# Block Protocol

## `BlockProtocol`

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
```

**Relationships.**
- Used as `discover::<BlockProtocol>()` to find block device attachments.

---

## `BlockConfig`

```rust
/// Static properties of an attached block device.
#[derive(Message)]
pub struct BlockConfig {
    /// Total number of addressable sectors.
    pub capacity: u64,

    /// Required transfer unit in bytes (typically 512).
    pub block_size: u32,

    /// Maximum number of buffer segments per request.
    pub max_segments: u32,

    /// Maximum bytes per segment.
    pub max_segment_bytes: u32,

    /// Whether all writes are rejected by the attachment.
    pub read_only: bool,
}
```

**Relationships.**
- Obtained through `Device::config()` after discovery.
- The frontend uses `capacity` and `block_size` to validate sector ranges.
- `max_segments` and `max_segment_bytes` bound each request's buffer list.
- `read_only` means the attachment will reject `BlockRequest::Write`.

---

## `BlockRequest`

```rust
/// A block operation within an attached device's authorized sector range.
#[derive(Message)]
pub enum BlockRequest {
    /// Reads sectors into host-writable buffers.
    Read {
        /// Starting sector number.  Must be within `[0, capacity)`.
        sector: u64,

        /// Destination buffers.  The host writes data into these.
        /// Number of segments must not exceed `max_segments`.
        /// Each segment's length must be a multiple of `block_size`
        /// and must not exceed `max_segment_bytes`.
        buffers: BoundedVec<Slice<Arc<DmaStream>>>,
    },

    /// Writes bytes from host-readable buffers.
    Write {
        sector: u64,
        buffers: BoundedVec<Slice<Arc<DmaStream>>>,
    },

    /// Persists all preceding accepted writes to stable storage.
    /// Completes only after the device confirms the flush.
    Flush,
}
```

**Essential.**

- `Read` requires the buffers to permit host write access
  (`FromDevice` or `FromAndToDevice` or `DmaCoherent`).
- `Write` requires the buffers to permit host read access
  (`ToDevice` or `FromAndToDevice` or `DmaCoherent`).
- The framework checks these direction requirements during admission.
- `Flush` is an ordering barrier: the sequencer holds later writes
  until the flush completes.
- Unsupported flush is reported during `open_queue` negotiation.

**Relationships.**
- Submitted through `Queue::try_submit`.
- The backend receives `host::BlockRequest` (host-local view).

---

## `BlockReply`

```rust
/// Published only after every buffer access has ended.
#[derive(Message)]
pub struct BlockReply {
    pub status: BlockStatus,
}
```

**Relationships.**
- Returned in `Completion<BlockReply>` from `Queue::try_pop_completion`.

---

## `BlockStatus`

```rust
/// Completion status of a block operation.
/// Specific variants are not yet determined.
#[derive(Message)]
pub enum BlockStatus {
    /// The operation completed successfully.
    Success,
    /// The operation failed with a device-level error.
    IoError,
}
```

**Note.** The exact set of status variants requires further design
(input/output error, not-ready, medium-error, etc.).
The variants listed here are provisional.

**Relationships.**
- Contained in `BlockReply::status`.
- `Success` means the frontend may read the bytes after `sync_from_device`.
- `IoError` means the operation failed; buffer contents are undefined.