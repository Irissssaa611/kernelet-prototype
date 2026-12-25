// SPDX-License-Identifier: MPL-2.0
//! Shared x86-64 service ABI. All integers are little endian.
//!
//! Unused arguments must be zero. IDs are instance-local, monotonically allocated,
//! never reused, and fit in a positive i64. A negative return is a Linux errno.
//! Wire messages have alignment one, no padding, and at most MAX_WIRE_SIZE bytes.
//! Control records below use C layout; all reserved fields must be zero.

pub const VERSION: u32 = 1;
pub const MAX_WIRE_SIZE: usize = 4096;
pub const RETURN_BATCH: usize = 16;
pub const MAX_DEPTH: u32 = 256;
pub const MAX_BUFFER_SLOTS: u32 = 1024;
pub const MAX_BUFFER_PAGES: u32 = 256;
pub const MAX_QUEUES: usize = 64;
pub const MAX_ATTACHMENTS: usize = 16;

pub const DISCOVER: u64 = 0; // protocol, index, DeviceInfo*, 0
pub const GET_CONFIG: u64 = 1; // attachment, bytes*, exact length, 0
pub const OPEN_QUEUE: u64 = 2; // attachment, QueueOptions*, 0, 0
pub const CLOSE_QUEUE: u64 = 3; // queue, 0, 0, 0; remains drainable until RETIRE_QUEUE
pub const SUBMIT: u64 = 4; // queue, bytes*, exact length, tag
pub const POP: u64 = 5; // queue, PopOut*, mode (0=full, 1=prefix), 0; returns 0 or 1
pub const CANCEL: u64 = 6; // queue, request sequence, 0, 0; use POP to drain returns
pub const BIND_IRQ: u64 = 7; // source (=queue), line (0..255 or UNBOUND), 0, 0
pub const TAKE_EVENTS: u64 = 8; // source, 0, 0, 0; returns and clears bits
pub const REARM: u64 = 9; // source, mode (0=check, 1=acknowledge queue causes), 0, 0
// REARM returns 1=armed, 0=drain again. Queue mode 1 clears all latched causes
// and checks completion/return records atomically with publication. The caller
// must retry blocked submissions; capacity causes are consumed in either result.
// Endpoint REARM only accepts mode 0.
pub const PIPE_RESERVE: u64 = 10;
pub const PIPE_COMMIT: u64 = 11;
pub const PIPE_SET_INTEREST: u64 = 12;
pub const PIPE_CLOSE: u64 = 13;
/// Explicit acknowledgement after CLOSE, all returns, and all completions.
/// Returns EBUSY while requests, leases, or unread records remain.
pub const RETIRE_QUEUE: u64 = 14;
pub const UNBOUND: u64 = u64::MAX;

pub const COMPLETION_AVAILABLE: u32 = 1;
pub const CAPACITY_AVAILABLE: u32 = 2;
pub const BUFFER_RETURNED: u32 = 4;
pub const ACCESS_READ: u32 = 1;
pub const ACCESS_WRITE: u32 = 2;

pub const ENOENT: i32 = 2;
pub const EIO: i32 = 5;
pub const EAGAIN: i32 = 11;
pub const ENOMEM: i32 = 12;
pub const EFAULT: i32 = 14;
pub const EBUSY: i32 = 16;
pub const ENODEV: i32 = 19;
pub const EINVAL: i32 = 22;
pub const ENOSPC: i32 = 28;
pub const EOVERFLOW: i32 = 75;
pub const EOPNOTSUPP: i32 = 95;
pub const ESHUTDOWN: i32 = 108;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Digests {
    pub config: u64,
    pub request: u64,
    pub reply: u64,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DeviceInfo {
    pub attachment: u32,
    pub abi_version: u32,
    pub digests: Digests,
    pub config_len: u32,
    pub reserved: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct QueueOptions {
    pub depth: u32,
    pub buffer_slots: u32,
    pub max_buffer_pages: u32,
    pub reserved: u32,
    pub digests: Digests,
}
/// Buffer message wire bytes are these fields in order, little endian (24 bytes).
/// `paddr` is an absolute sandbox physical address (grant-base-relative address
/// space, NOT a Linux physical address); only grant data pages are admissible.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BufferDescriptor {
    pub paddr: u64,
    pub len: u64,
    pub slot: u32,
    pub access: u32,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
/// IDs are provisional until a successful POP delivers their reply. A failed
/// encode or queue closure before POP retires them and resets the affected pipe.
pub struct EndpointDescriptor {
    pub id: u64,
}
/// Shared boot record: image atomically swaps each pending word to zero.
#[repr(C, align(64))]
pub struct IrqLines {
    pub pending: [core::sync::atomic::AtomicU64; 4],
}
/// `error` is zero for a reply, or RequestError's positive discriminant.
/// `reply_len` is zero on error. `returns[..return_count]` are slot indices.
/// `more_returns` is 0/1. Even POP=0 may return slots.
/// In full mode all unused bytes are zero. Prefix mode copies only the header
/// through `returns` and `reply_len` reply bytes; unused return entries are zero
/// and the reply tail is untouched. Output must have room for a full PopOut.
/// Both modes consume nothing on copy failure; ignore all output on error.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PopOut {
    pub request: u64,
    pub tag: u64,
    pub error: u32,
    pub reply_len: u32,
    pub return_count: u32,
    pub more_returns: u32,
    pub returns: [u32; RETURN_BATCH],
    pub reply: [u8; MAX_WIRE_SIZE],
}
impl Default for PopOut {
    fn default() -> Self {
        Self {
            request: 0,
            tag: 0,
            error: 0,
            reply_len: 0,
            return_count: 0,
            more_returns: 0,
            returns: [0; RETURN_BATCH],
            reply: [0; MAX_WIRE_SIZE],
        }
    }
}
const _: () = {
    assert!(core::mem::size_of::<DeviceInfo>() == 40);
    assert!(core::mem::size_of::<QueueOptions>() == 40);
    assert!(core::mem::size_of::<BufferDescriptor>() == 24);
    assert!(core::mem::size_of::<PopOut>() == 4192);
};

/// Endpoint sources occupy bit 62; queue IDs never reach this namespace.
pub const PIPE_SOURCE: u64 = 1 << 62;
pub const MAX_ENDPOINTS: usize = 1024;
pub const MAX_REPLY_ENDPOINTS: usize = 16;
pub const PIPE_READINESS: u64 = 15;
pub const PIPE_CANCEL: u64 = 16;
pub const PIPE_DATA_AVAILABLE: u32 = 1;
pub const PIPE_SPACE_AVAILABLE: u32 = 2;
pub const PIPE_PEER_CLOSED: u32 = 4;
pub const PIPE_RESET: u32 = 8;
pub const PIPE_LOCAL_CLOSED: u32 = 16;
pub const EPIPE: i32 = 32;
pub const ECONNRESET: i32 = 104;
pub const DEFAULT_PIPE_CAPACITY: usize = 1024 * 1024;
pub const MAX_PIPE_CAPACITY: usize = 16 * 1024 * 1024;

/// PIPE_RESERVE(endpoint, limit, PipeReservation*, 0) returns 1, or 0 for EOF
/// (all fields zero). A positive limit is required. EAGAIN means unavailable;
/// EBUSY means a reservation already exists; EPIPE means closed; ECONNRESET
/// takes precedence over closure. The range is valid until commit/cancel;
/// the trusted image must stop accessing it BEFORE either operation or CLOSE.
/// No locks span a reservation. Exactly one reservation per endpoint is allowed.
/// On output-copy failure the reservation is cancelled and the output ignored.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct PipeReservation {
    pub address: u64,
    pub len: u64,
    pub token: u64,
}
/// PIPE_COMMIT(endpoint, token, count, 0) releases the claim and publishes/releases
/// a prefix. count must not exceed len; image code must also enforce its copied
/// progress. Even rejected finalization releases a matching claim. An incorrect
/// token returns EINVAL without affecting the live claim. PIPE_CANCEL(endpoint,
/// token, 0, 0) releases without progress, including after reset/close.
/// PIPE_CLOSE(endpoint, 0, 0, 0) closes and retires the role; EBUSY if reserved.
/// PIPE_SET_INTEREST(endpoint, mask, threshold, 0) requests one ordinary event
/// and arms IRQ delivery atomically, returning 0 on success. mask is the role's
/// ordinary bit and threshold is 1..=capacity; (0, 0) cancels demand without clearing latched events. Invalid
/// masks/thresholds return EINVAL without changing state. Concurrent requests
/// coalesce at the minimum threshold, so no caller postpones another waiter.
/// The request is consumed when unreserved data/space meets the threshold,
/// immediately if already met. Commits without demand publish no ordinary event.
/// Close/reset/local-close retire ordinary demand and publish unconditionally;
/// their state survives event consumption.
/// A request after a terminal transition publishes that terminal cause again.
/// BIND_IRQ/TAKE_EVENTS/REARM accept endpoint IDs as well as queue IDs.
/// TAKE_EVENTS(endpoint, 0, 0, 0) clears causes and suppresses delivery.
/// TAKE_EVENTS(endpoint, 1, 0, 0) clears causes and arms delivery atomically, leaving
/// outstanding demand unchanged. Both return consumed cause bits. The latter
/// mode is endpoint-only; other modes return EINVAL. Request and take/rearm
/// select the calling vCPU as the preferred target. REARM checks latched causes,
/// never readiness levels; 1 means armed, 0 means drain again. Binding initially suppresses delivery.
/// All notification state changes serialize with publication under the pipe lock.
/// PIPE_READINESS(endpoint, PipeReadiness*, 0, 0) has no side effects.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct PipeReadiness {
    /// Free bytes for producer, published bytes for consumer (zero after reset).
    pub bytes: u64,
    /// Bit 0: peer closed; bit 1: reset; bit 2: local role closed.
    pub flags: u32,
    /// Fixed ring capacity in bytes (4 KiB through 16 MiB).
    pub capacity: u32,
}
/// Shared digest recipe for the host/image endpoint implementations.
pub const fn endpoint_digest(producer: bool) -> u64 {
    crate::digest_layout::<[u8; 8]>(crate::digest_bytes(
        crate::FNV_OFFSET,
        if producer {
            b"Producer:endpoint:u64"
        } else {
            b"Consumer:endpoint:u64"
        },
    ))
}

/// PIPE_COPY(endpoint, PipeCopy*, 0, 0): reserve, tenant copy, and commit in one
/// service. At most 1 MiB and one contiguous ring prefix per call. flags bit 0
/// selects production (otherwise consumption); bit 1 requests consume/peek.
/// Input bytes/fault/status must be zero. Output bytes counts copied bytes;
/// status is a positive commit errno (zero on success), fault is an x86 page
/// fault error code or u64::MAX on success. Copy faults commit their successful
/// prefix; the image resolves the fault and can retry the remaining suffix.
/// No reservation survives the call. The copy itself never sleeps.
pub const PIPE_COPY: u64 = 17;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PipeCopy {
    pub address: u64,
    pub len: u64,
    pub bytes: u64,
    pub fault: u64,
    pub flags: u32,
    pub status: i32,
}
