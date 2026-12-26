// SPDX-License-Identifier: MPL-2.0

//! Shared x86-64 service ABI. All integers are little endian.
//!
//! Unused arguments must be zero.
//! Queue and endpoint IDs are instance-local; request sequences are queue-local.
//! Attachment IDs count from zero.
//! IDs are monotonically allocated, never reused within their scope, and fit in a nonnegative `i64`.
//! A negative return is a Linux errno.
//! Wire messages have alignment one, no padding, and at most `MAX_WIRE_SIZE` bytes.
//! Control records below use C layout; all reserved fields must be zero.

/// Discovers a device: `(protocol, index, DeviceInfo*, 0)`.
pub const DISCOVER: u64 = 0;
/// Copies configuration: `(attachment, bytes*, exact_length, 0)`.
pub const GET_CONFIG: u64 = 1;
/// Opens a queue: `(attachment, QueueOptions*, 0, 0)`.
pub const OPEN_QUEUE: u64 = 2;
/// Closes a queue: `(queue, 0, 0, 0)`; it remains drainable until `RETIRE_QUEUE`.
pub const CLOSE_QUEUE: u64 = 3;
/// Submits a request: `(queue, bytes*, exact_length, tag)`.
pub const SUBMIT: u64 = 4;
/// Pops a completion and returns: `(queue, PopOut*, mode, 0)`; returns zero or one.
/// Accepts `POP_FULL` or `POP_PREFIX`; both consume nothing on copy failure.
pub const POP: u64 = 5;
/// Cancels a request: `(queue, sequence, 0, 0)`; use `POP` to drain returns.
pub const CANCEL: u64 = 6;
/// Binds an IRQ: `(source, line, 0, 0)`.
/// Sources are queue or endpoint IDs; lines are `0..IRQ_LINES` or `UNBOUND`.
/// Binding initially suppresses delivery.
pub const BIND_IRQ: u64 = 7;
/// Takes latched causes: `(source, mode, 0, 0)`; returns and clears event bits.
/// `TAKE_EVENTS_DISARM` suppresses delivery.
/// Endpoint-only `TAKE_EVENTS_REARM` atomically arms delivery, leaving demand unchanged.
/// Other modes return `EINVAL`; take/rearm selects the calling vCPU as preferred target.
pub const TAKE_EVENTS: u64 = 8;
/// Rearms delivery: `(source, mode, 0, 0)`; returns one if armed, zero otherwise.
/// An unbound queue always returns zero, even with nothing to drain.
/// `REARM_ACKNOWLEDGE` clears queue causes and checks unread records atomically.
/// The return is readiness-to-arm, not an event mask (unlike `TAKE_EVENTS_REARM`).
/// The caller must retry blocked submissions; capacity causes are consumed either way.
/// Endpoints accept only `REARM_CHECK` and check latched causes, not readiness levels.
pub const REARM: u64 = 9;
/// Reserves a pipe prefix: `(endpoint, positive_limit, PipeReservation*, 0)`.
/// Returns one, or zero for EOF with a zeroed record.
/// `EAGAIN` means unavailable; `EBUSY` means already reserved; `EPIPE` means closed.
/// `ECONNRESET` takes precedence over closure.
/// The range is valid until commit/cancel; the image must stop accessing it first.
/// No lock spans the reservation, and each endpoint permits only one reservation.
/// Output-copy failure cancels the reservation; ignore the output on failure.
pub const PIPE_RESERVE: u64 = 10;
/// Commits a reserved prefix: `(endpoint, token, count, 0)`.
/// `count` must not exceed the reservation length or the image's copied progress.
/// Rejected finalization releases a matching claim; a wrong token returns `EINVAL`
/// without affecting the live claim.
pub const PIPE_COMMIT: u64 = 11;
/// Requests one notification: `(endpoint, mask, threshold, 0)`; returns zero.
/// `mask` is the role's ordinary event bit and `threshold` is `1..=capacity`.
/// `(0, 0)` cancels demand, preserves latched events and arms delivery;
/// already latched events raise the line immediately.
/// Invalid masks/thresholds return `EINVAL` without changing state.
/// Concurrent requests coalesce at the minimum threshold.
/// Unreserved data/space satisfying the threshold consumes demand, immediately if ready.
/// Commits without demand publish no ordinary event.
/// Close/reset/local-close retire demand and publish unconditionally;
/// terminal state survives event consumption, and a new request republishes it.
/// Notification state changes serialize with publication under the pipe lock.
/// The calling vCPU becomes the preferred notification target.
pub const PIPE_REQUEST: u64 = 12;
/// Closes and retires a pipe role: `(endpoint, 0, 0, 0)`; `EBUSY` if reserved.
pub const PIPE_CLOSE: u64 = 13;
/// Retires a drained, closed queue: `(queue, 0, 0, 0)`.
/// Returns `EBUSY` while requests, leases or unread records remain.
pub const RETIRE_QUEUE: u64 = 14;
/// Reads a side-effect-free snapshot: `(endpoint, PipeReadiness*, 0, 0)`.
pub const PIPE_READINESS: u64 = 15;
/// Releases a reservation without progress: `(endpoint, token, 0, 0)`.
/// Cancellation is valid even after reset or close.
pub const PIPE_CANCEL: u64 = 16;
/// Copies a pipe prefix: `(endpoint, PipeCopy*, 0, 0)`.
/// Reserves, copies and finalizes at most `PIPE_COPY_MAX_BYTES` contiguous bytes.
/// `PIPE_COPY_PRODUCE` selects production; otherwise the call consumes bytes.
/// Consumer-only `PIPE_COPY_PEEK` copies but releases no bytes, even after a fault.
/// Input `bytes`, `fault` and `status` must be zero.
/// Output `bytes` counts copied bytes; `status` is a positive commit errno or zero.
/// `fault` is an x86 page-fault error code or `PIPE_COPY_NO_FAULT` on success.
/// Non-peek copy faults commit their successful prefix; the image can resolve
/// the fault and retry the remaining suffix.
/// No reservation survives the call, and the copy itself never sleeps.
pub const PIPE_COPY: u64 = 17;

pub const POP_FULL: u64 = 0;
pub const POP_PREFIX: u64 = 1;
pub const REARM_CHECK: u64 = 0;
pub const REARM_ACKNOWLEDGE: u64 = 1;
pub const TAKE_EVENTS_DISARM: u64 = 0;
pub const TAKE_EVENTS_REARM: u64 = 1;
/// Produces bytes instead of consuming them.
pub const PIPE_COPY_PRODUCE: u32 = 1;
/// Peeks at consumer bytes without releasing them; incompatible with production.
pub const PIPE_COPY_PEEK: u32 = 2;
pub const PIPE_COPY_NO_FAULT: u64 = u64::MAX;
pub const UNBOUND: u64 = u64::MAX;

pub const COMPLETION_AVAILABLE: u32 = 1;
pub const CAPACITY_AVAILABLE: u32 = 2;
pub const BUFFER_RETURNED: u32 = 4;
pub const ACCESS_READ: u32 = 1;
pub const ACCESS_WRITE: u32 = 2;
pub const PIPE_DATA_AVAILABLE: u32 = 1;
pub const PIPE_SPACE_AVAILABLE: u32 = 2;
pub const PIPE_PEER_CLOSED: u32 = 4;
pub const PIPE_RESET: u32 = 8;
pub const PIPE_LOCAL_CLOSED: u32 = 16;
/// Readiness flags have their own encoding, distinct from notification events.
pub const READY_PEER_CLOSED: u32 = 1;
pub const READY_RESET: u32 = 2;
pub const READY_LOCAL_CLOSED: u32 = 4;

// Linux include/uapi/asm-generic/poll.h.
pub const POLLIN: u32 = 0x0001;
pub const POLLOUT: u32 = 0x0004;
pub const POLLERR: u32 = 0x0008;
pub const POLLHUP: u32 = 0x0010;
pub const POLLRDNORM: u32 = 0x0040;
pub const POLLWRNORM: u32 = 0x0100;
pub const POLLRDHUP: u32 = 0x2000;

// Linux errno values; C consumers use the kernel's errno definitions.
pub const EPERM: i32 = 1;
pub const ENOENT: i32 = 2;
pub const EIO: i32 = 5;
pub const EAGAIN: i32 = 11;
pub const ENOMEM: i32 = 12;
pub const EACCES: i32 = 13;
pub const EFAULT: i32 = 14;
pub const EBUSY: i32 = 16;
pub const ENODEV: i32 = 19;
pub const EINVAL: i32 = 22;
pub const ENOSPC: i32 = 28;
pub const EROFS: i32 = 30;
pub const EPIPE: i32 = 32;
pub const EOVERFLOW: i32 = 75;
pub const EOPNOTSUPP: i32 = 95;
pub const EADDRINUSE: i32 = 98;
pub const ECONNRESET: i32 = 104;
pub const ENOTCONN: i32 = 107;
pub const ESHUTDOWN: i32 = 108;
pub const ECONNREFUSED: i32 = 111;
pub const EHOSTUNREACH: i32 = 113;
pub const EALREADY: i32 = 114;
pub const EINPROGRESS: i32 = 115;

// Attachment values shared with endovisor/uapi/endovisor.h.
pub const DEVICE_BLOCK: u32 = 1;
pub const DEVICE_NET: u32 = 2;
pub const DEVICE_RAMDISK: u32 = 3;
pub const DEVICE_VSOCK: u32 = 4;
pub const DEVICE_READONLY: u32 = 1;

// Block target adapter operations and bounds, shared with typedio_block.c.
pub const BLOCK_READ: u32 = 0;
pub const BLOCK_WRITE: u32 = 1;
pub const BLOCK_FLUSH: u32 = 2;
pub const BLOCK_MAX_REQUEST_BYTES: u32 = 1024 * 1024;
pub const BLOCK_MAX_SEGMENTS: usize = 32;
// Each segment may span up to MAX_BUFFER_PAGES pages.
pub const BLOCK_MAX_IO_VECTORS: usize = BLOCK_MAX_SEGMENTS * MAX_BUFFER_PAGES as usize;
pub const BLOCK_SECTOR_SIZE: usize = 512;
pub const BLOCK_QUEUES: usize = 1;
pub const VSOCK_HOST_CID: u32 = 2;
pub const VSOCK_FIRST_GUEST_CID: u32 = VSOCK_HOST_CID + 1;
pub const VSOCK_CID_ANY: u32 = u32::MAX;
pub const VSOCK_DEFAULT_MAX_FLOWS: u32 = 128;
pub const VSOCK_CONTROL_QUEUES: u32 = 2;

pub const VERSION: u32 = 1;
/// x86-64 grant page size.
pub const PAGE_SIZE: usize = 4096;
pub const MAX_WIRE_SIZE: usize = PAGE_SIZE;
/// Largest service metadata record, the POP header and reply.
pub const MAX_METADATA_COPY: usize = 32 + RETURN_BATCH * 4 + MAX_WIRE_SIZE;
pub const VSOCK_SPIN_DEFAULT_US: u32 = 20;
pub const VSOCK_SPIN_INITIAL_US: u32 = 4;
pub const VSOCK_SPIN_STEP_US: u32 = 2;
pub const VSOCK_SPIN_MAX_US: u32 = 50;
pub const RETURN_BATCH: usize = 16;
pub const MAX_DEPTH: u32 = 256;
pub const MAX_BUFFER_SLOTS: u32 = 1024;
pub const MAX_BUFFER_PAGES: u32 = 256;
pub const MAX_QUEUES: usize = 64;
pub const MAX_ATTACHMENTS: usize = 16;
pub const IRQ_LINES: usize = 256;
pub const IRQ_PENDING_WORDS: usize = IRQ_LINES / u64::BITS as usize;
/// Endpoint sources occupy bit 62; queue IDs never reach this namespace.
pub const PIPE_SOURCE: u64 = 1 << 62;
pub const MAX_ENDPOINTS: usize = 1024;
pub const MAX_REPLY_ENDPOINTS: usize = 16;
pub const DEFAULT_PIPE_CAPACITY: usize = 1024 * 1024;
pub const MAX_PIPE_CAPACITY: usize = 16 * 1024 * 1024;
pub const PIPE_COPY_MAX_BYTES: usize = 1024 * 1024;
pub const TENANT_USER_END: u64 = 0x0000_8000_0000_0000;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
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

/// A buffer descriptor encoded as little-endian fields in declaration order.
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

impl BufferDescriptor {
    /// Encodes each field in little-endian declaration order.
    pub fn to_wire(self) -> [u8; core::mem::size_of::<Self>()] {
        use core::mem::{offset_of, size_of};
        let mut wire = [0; size_of::<Self>()];
        wire[offset_of!(Self, paddr)..offset_of!(Self, paddr) + size_of::<u64>()]
            .copy_from_slice(&self.paddr.to_le_bytes());
        wire[offset_of!(Self, len)..offset_of!(Self, len) + size_of::<u64>()]
            .copy_from_slice(&self.len.to_le_bytes());
        wire[offset_of!(Self, slot)..offset_of!(Self, slot) + size_of::<u32>()]
            .copy_from_slice(&self.slot.to_le_bytes());
        wire[offset_of!(Self, access)..offset_of!(Self, access) + size_of::<u32>()]
            .copy_from_slice(&self.access.to_le_bytes());
        wire
    }

    /// Decodes little-endian fields without requiring aligned input.
    pub fn from_wire(wire: &[u8; core::mem::size_of::<Self>()]) -> Self {
        use core::mem::{offset_of, size_of};
        Self {
            paddr: u64::from_le_bytes(
                wire[offset_of!(Self, paddr)..offset_of!(Self, paddr) + size_of::<u64>()]
                    .try_into()
                    .unwrap(),
            ),
            len: u64::from_le_bytes(
                wire[offset_of!(Self, len)..offset_of!(Self, len) + size_of::<u64>()]
                    .try_into()
                    .unwrap(),
            ),
            slot: u32::from_le_bytes(
                wire[offset_of!(Self, slot)..offset_of!(Self, slot) + size_of::<u32>()]
                    .try_into()
                    .unwrap(),
            ),
            access: u32::from_le_bytes(
                wire[offset_of!(Self, access)..offset_of!(Self, access) + size_of::<u32>()]
                    .try_into()
                    .unwrap(),
            ),
        }
    }
}

/// An endpoint identity delivered in a reply.
/// IDs are provisional until a successful `POP` delivers their reply.
/// Failed encoding or queue closure before `POP` retires them and resets the pipe.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct EndpointDescriptor {
    pub id: u64,
}

/// Shared boot record containing the pending IRQ-line bitset.
/// The host sets bits with atomic OR; the image claims each observed bit with
/// atomic AND under its line allocator lock before dispatch.
#[repr(C, align(64))]
pub struct IrqLines {
    pub pending: [core::sync::atomic::AtomicU64; IRQ_PENDING_WORDS],
}

/// A completion and batch of returned buffer slots.
/// `error` is zero for a reply, or `RequestError`'s positive discriminant.
/// `reply_len` is zero on error. `returns[..return_count]` are slot indices.
/// `more_returns` is 0/1. Even `POP=0` may return slots.
/// In full mode all unused bytes are zero. Prefix mode copies only the header
/// through `returns` and `reply_len` reply bytes; unused return entries are zero
/// and the reply tail is untouched. Output must have room for a full `PopOut`.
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

/// The output record of [`PIPE_RESERVE`].
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PipeReservation {
    pub address: u64,
    pub len: u64,
    pub token: u64,
}

/// A side-effect-free readiness snapshot of one pipe role.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PipeReadiness {
    /// Free bytes for producer, published bytes for consumer (zero after reset).
    pub bytes: u64,
    /// The `READY_PEER_CLOSED`, `READY_RESET` and `READY_LOCAL_CLOSED` bits.
    pub flags: u32,
    /// Fixed ring capacity in bytes (4 KiB through 16 MiB).
    pub capacity: u32,
}

/// The input and output record of [`PIPE_COPY`].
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

/// Computes a producer's one-shot wake threshold in bytes.
pub fn producer_wake_threshold(remaining_bytes: usize, capacity: usize) -> usize {
    remaining_bytes.min(capacity / 2).max(1)
}

/// The role encoded in an endpoint message digest.
#[derive(Clone, Copy)]
pub enum EndpointRole {
    Producer,
    Consumer,
}

/// Computes the shared host/image endpoint message digest.
pub const fn endpoint_role_digest(role: EndpointRole) -> u64 {
    crate::digest_layout::<[u8; core::mem::size_of::<EndpointDescriptor>()]>(crate::digest_bytes(
        crate::FNV_OFFSET,
        match role {
            EndpointRole::Producer => b"Producer:endpoint:u64",
            EndpointRole::Consumer => b"Consumer:endpoint:u64",
        },
    ))
}

/// Computes the shared host/image buffer message digest.
pub const fn buffer_digest<A: crate::Access>() -> u64 {
    crate::digest_layout::<[u8; core::mem::size_of::<BufferDescriptor>()]>(crate::digest_word(
        crate::digest_bytes(
            crate::FNV_OFFSET,
            b"KletBuf:paddr:u64,len:u64,slot:u32,access:u32",
        ),
        A::WIRE as u64,
    ))
}

const _: () = {
    use core::mem::{align_of, offset_of, size_of};
    assert!(size_of::<Digests>() == 24);
    assert!(size_of::<DeviceInfo>() == 40);
    assert!(size_of::<QueueOptions>() == 40);
    assert!(size_of::<BufferDescriptor>() == 24);
    assert!(size_of::<EndpointDescriptor>() == 8);
    assert!(size_of::<PopOut>() == MAX_METADATA_COPY);
    assert!(size_of::<PipeReservation>() == 24);
    assert!(offset_of!(PipeReservation, token) == 16);
    assert!(size_of::<PipeReadiness>() == 16);
    assert!(offset_of!(PipeReadiness, capacity) == 12);
    assert!(size_of::<PipeCopy>() == 40);
    assert!(offset_of!(PipeCopy, status) == 36);
    assert!(size_of::<IrqLines>() == 64);
    assert!(align_of::<IrqLines>() == 64);
    assert!(IRQ_LINES.is_multiple_of(u64::BITS as usize));
};
