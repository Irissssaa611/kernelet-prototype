// SPDX-License-Identifier: MPL-2.0

//! Trusted file adapter. Preparation may sleep; starting prepared work is IRQ-safe
//! with `StartContext::Interrupt`. Linux owns the vectors until its final completion.

use alloc::boxed::Box;
use core::{ffi::c_void, ptr::NonNull};

use super::{
    KletBuf,
    sys::{self, TargetInfo},
};
use crate::{Access, BoundedVec, Readable, Writable, abi};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TargetStatus {
    Success,
    IoError,
    Invalid,
    ReadOnly,
    Unsupported,
    NoSpace,
}

impl TargetStatus {
    fn from_result(result: i64, expected: usize) -> Self {
        match result {
            n if n >= 0 && n as u64 == expected as u64 => Self::Success,
            n if n == -i64::from(abi::EINVAL) => Self::Invalid,
            n if [
                -i64::from(abi::EROFS),
                -i64::from(abi::EACCES),
                -i64::from(abi::EPERM),
            ]
            .contains(&n) =>
            {
                Self::ReadOnly
            }
            n if n == -i64::from(abi::EOPNOTSUPP) => Self::Unsupported,
            n if n == -i64::from(abi::ENOSPC) => Self::NoSpace,
            _ => Self::IoError, // Includes short transfers: failure is not rollback.
        }
    }
}

// Uses the same ABI constants exported to C by typedio/core/export_abi.py.
#[repr(u32)]
#[derive(Clone, Copy, Eq, PartialEq)]
enum BlockOperation {
    Read = abi::BLOCK_READ,
    Write = abi::BLOCK_WRITE,
    Flush = abi::BLOCK_FLUSH,
}

/// Access permissions requested for a backing file.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum AccessMode {
    ReadOnly,
    ReadWrite,
}

/// Context in which prepared I/O begins.
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum StartContext {
    Process,
    Interrupt,
}

/// Owns a reference to the holder's file, independently of its descriptor table.
pub struct BlockTarget {
    raw: NonNull<c_void>,
    info: TargetInfo,
    read_only: bool,
}

// SAFETY: The retained file supports concurrent positional I/O; metadata is immutable.
unsafe impl Send for BlockTarget {}
// SAFETY: All mutable request state is separately allocated per operation.
unsafe impl Sync for BlockTarget {}
impl BlockTarget {
    pub fn open_with_access(fd: i32, access: AccessMode) -> Result<Self, i32> {
        let read_only = access == AccessMode::ReadOnly;
        let mut info = TargetInfo::default();
        let mut error = -abi::EINVAL;
        // SAFETY: C validates the descriptor and initializes these private outputs.
        let raw = unsafe { sys::tio_c_block_open(fd, read_only, &mut info, &mut error) };
        Ok(Self {
            raw: NonNull::new(raw).ok_or(-error)?,
            info,
            read_only,
        })
    }

    pub fn capacity_bytes(&self) -> u64 {
        self.info.capacity
    }

    pub fn logical_block_size(&self) -> u32 {
        self.info.logical_block_size
    }

    pub fn flush_supported(&self) -> bool {
        self.info.flush_supported != 0
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Prepares a read, retaining its buffers until completion or cancellation.
    /// On failure buffers are dropped and the unconsumed completion and status are returned.
    pub fn read<T: Completion, const N: usize>(
        &self,
        offset: u64,
        buffers: BoundedVec<KletBuf<Writable>, N>,
        completion: T,
    ) -> Result<PreparedIo, (T, TargetStatus)> {
        self.prepare(BlockOperation::Read, offset, buffers, completion)
    }

    /// Prepares a write; on failure drops buffers and returns completion and status.
    pub fn write<T: Completion, const N: usize>(
        &self,
        offset: u64,
        buffers: BoundedVec<KletBuf<Readable>, N>,
        completion: T,
    ) -> Result<PreparedIo, (T, TargetStatus)> {
        self.prepare(BlockOperation::Write, offset, buffers, completion)
    }

    /// Prepares a flush; on failure returns the unconsumed completion and status.
    pub fn flush<T: Completion>(&self, completion: T) -> Result<PreparedIo, (T, TargetStatus)> {
        self.prepare(
            BlockOperation::Flush,
            0,
            BoundedVec::<KletBuf<Readable>, 0>::default(),
            completion,
        )
    }

    fn prepare<A: Access, T: Completion, const N: usize>(
        &self,
        operation: BlockOperation,
        offset: u64,
        buffers: BoundedVec<KletBuf<A>, N>,
        completion: T,
    ) -> Result<PreparedIo, (T, TargetStatus)> {
        let mut bytes = 0usize;
        let mut vectors = 0usize;
        // Protocol addresses use sectors; DIO alignment is a per-request C choice.
        let alignment = abi::BLOCK_SECTOR_SIZE;
        let valid = buffers.iter().all(|buffer| {
            let (pages, _, len) = buffer.pages();
            bytes = bytes.saturating_add(len);
            vectors = vectors.saturating_add(pages.len());
            len.is_multiple_of(alignment)
        });
        let error = if operation == BlockOperation::Write && self.read_only {
            Some(TargetStatus::ReadOnly)
        } else if operation == BlockOperation::Flush && !self.flush_supported() {
            Some(TargetStatus::Unsupported)
        } else if !valid
            || !offset.is_multiple_of(alignment as u64)
            || bytes > abi::BLOCK_MAX_REQUEST_BYTES as usize
            || vectors > abi::BLOCK_MAX_IO_VECTORS
            || (operation != BlockOperation::Flush && bytes == 0)
            || offset
                .checked_add(bytes as u64)
                .is_none_or(|end| end > self.capacity_bytes() || end > i64::MAX as u64)
        {
            Some(TargetStatus::Invalid)
        } else {
            None
        };
        if let Some(status) = error {
            drop(buffers);
            return Err((completion, status));
        }
        // Allocate before moving ownership, so allocation failure preserves the
        // completion obligation instead of dropping an unfinished completer.
        let Ok(storage) = Box::<Context<A, T, N>>::try_new_uninit() else {
            drop(buffers);
            return Err((completion, TargetStatus::IoError));
        };
        let context = Box::into_raw(Box::write(
            storage,
            Context {
                buffers,
                completion,
                bytes,
            },
        ));
        // SAFETY: The context is uniquely owned and the C request invokes its
        // callbacks only after start/cancel; it retains its own file reference.
        let raw = unsafe {
            sys::tio_c_block_prepare(
                self.raw.as_ptr(),
                operation as u32,
                offset,
                bytes,
                vectors,
                complete::<A, T, N>,
                cancelled::<A, T, N>,
                context.cast(),
            )
        };
        let Some(raw) = NonNull::new(raw) else {
            // SAFETY: C retained nothing on failure and has not invoked callbacks.
            let Context {
                buffers,
                completion,
                ..
            } = *unsafe { Box::from_raw(context) };
            drop(buffers);
            return Err((completion, TargetStatus::IoError));
        };
        let mut index = 0;
        // SAFETY: C has not started I/O; the context remains uniquely owned here.
        for buffer in unsafe { &(*context).buffers }.iter() {
            let (pages, mut first, mut remaining) = buffer.pages();
            for &page in pages {
                let len = remaining.min(crate::abi::PAGE_SIZE - first);
                // SAFETY: Each entry is in the preallocated vector and names a
                // retained page. These bounded ranges cover the lease exactly.
                unsafe {
                    sys::tio_c_block_vector(raw.as_ptr(), index, page, first as u32, len as u32)
                };
                index += 1;
                remaining -= len;
                first = 0;
            }
        }
        Ok(PreparedIo { raw })
    }
}

impl Drop for BlockTarget {
    fn drop(&mut self) {
        // SAFETY: Unique target ownership; C's fput and reserved free are IRQ-safe.
        unsafe { sys::tio_c_block_close(self.raw.as_ptr()) }
    }
}

/// Completion policy supplied by a safe backend. Both methods must be IRQ-safe,
/// and `complete` must neither allocate nor block. Buffers are dropped first.
pub trait Completion: Send + 'static {
    fn is_cancelled(&self) -> bool;
    fn complete(self, status: TargetStatus);
}

struct Context<A: Access, T, const N: usize> {
    buffers: BoundedVec<KletBuf<A>, N>,
    completion: T,
    bytes: usize,
}

/// # Safety
/// `data` is the live Box<Context<A,T,N>> passed to prepare. Do not call after
/// or concurrently with complete, which consumes it.
unsafe extern "C" fn cancelled<A: Access, T: Completion, const N: usize>(
    data: *mut c_void,
) -> bool {
    // SAFETY: C calls only before starting I/O, while its unique context is live.
    unsafe { &*data.cast::<Context<A, T, N>>() }
        .completion
        .is_cancelled()
}

/// # Safety
/// Consume the original Box<Context<A,T,N>> exactly once, after all Linux page
/// accesses and cancellation checks have ended.
unsafe extern "C" fn complete<A: Access, T: Completion, const N: usize>(
    data: *mut c_void,
    result: i64,
) {
    // SAFETY: C calls exactly once after all file access to the leased pages ends.
    let Context {
        buffers,
        completion,
        bytes,
    } = *unsafe { Box::from_raw(data.cast::<Context<A, T, N>>()) };
    drop(buffers);
    completion.complete(TargetStatus::from_result(result, bytes));
}

/// Fully allocated I/O, including its worker continuation and completion state.
pub struct PreparedIo {
    raw: NonNull<c_void>,
}

// SAFETY: Unique ownership is transferred to a worker or to Linux's kiocb callback.
unsafe impl Send for PreparedIo {}
impl PreparedIo {
    /// Starts once, queuing reserved work when invoked from interrupt context.
    pub fn start_in(self, context: StartContext) {
        let deferred = context == StartContext::Interrupt;
        let raw = self.raw;
        core::mem::forget(self);
        // SAFETY: Ownership transfers to C, which handles inline/async completion.
        unsafe { sys::tio_c_block_start(raw.as_ptr(), deferred) }
    }
}

impl Drop for PreparedIo {
    fn drop(&mut self) {
        // SAFETY: Only unstarted work can be dropped; no Linux access has begun.
        unsafe { sys::tio_c_block_cancel(self.raw.as_ptr()) }
    }
}

#[cfg(test)]
mod tests {
    use super::TargetStatus;
    #[test]
    fn short_io_and_errno_mapping() {
        assert_eq!(TargetStatus::from_result(4096, 4096), TargetStatus::Success);
        assert_eq!(TargetStatus::from_result(0, 0), TargetStatus::Success);
        for result in [0, 512, -5, -125] {
            assert_eq!(
                TargetStatus::from_result(result, 4096),
                TargetStatus::IoError
            );
        }
        assert_eq!(TargetStatus::from_result(-30, 4096), TargetStatus::ReadOnly);
        assert_eq!(TargetStatus::from_result(-22, 4096), TargetStatus::Invalid);
        assert_eq!(TargetStatus::from_result(-95, 0), TargetStatus::Unsupported);
        assert_eq!(TargetStatus::from_result(-28, 4096), TargetStatus::NoSpace);
    }
}
