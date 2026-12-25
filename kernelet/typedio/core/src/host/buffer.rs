// SPDX-License-Identifier: MPL-2.0
//! Page-backed leases. A live lease contributes one strong queue reference.
use alloc::{sync::Arc, vec::Vec};
use core::{cell::UnsafeCell, marker::PhantomData, ptr::NonNull};

use super::{
    queue::{DecodeCx, EncodeCx, Queue, reserve_vec},
    sys,
};
use crate::{Access, BufferError, Message, Readable, TransferError, Writable, abi::*};
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SlotState {
    Free,
    Provisional,
    Leased,
    Returned,
}
struct Lease {
    pages: Vec<usize>,
    nr: usize,
    offset: usize,
    len: usize,
    queue: *const Queue,
}
pub(super) struct Slot {
    index: u32,
    lease: UnsafeCell<Lease>,
}
impl Slot {
    pub fn new(index: u32, max_pages: u32) -> Result<Self, i32> {
        let mut pages = reserve_vec(max_pages as usize)?;
        pages.resize(max_pages as usize, 0);
        Ok(Self {
            index,
            lease: UnsafeCell::new(Lease {
                pages,
                nr: 0,
                offset: 0,
                len: 0,
                queue: core::ptr::null(),
            }),
        })
    }
}
/// An owned page lease, never a slice of concurrently mutable guest memory.
pub struct KletBuf<A: Access> {
    slot: NonNull<Slot>,
    access: PhantomData<A>,
}
// SAFETY: A lease retains its slot and queue; payload is accessed only by C copies.
unsafe impl<A: Access> Send for KletBuf<A> {}
// SAFETY: No Rust references are made to shared page contents; lease metadata is immutable.
unsafe impl<A: Access> Sync for KletBuf<A> {}
impl<A: Access> KletBuf<A> {
    fn lease(&self) -> &Lease {
        // SAFETY: This wrapper holds the slot's unique lease and a strong queue count.
        // Fields remain immutable until its Drop; byte copies never borrow payload.
        unsafe { &*self.slot.as_ref().lease.get() }
    }
    pub fn len(&self) -> usize {
        self.lease().len
    }
    pub fn is_empty(&self) -> bool {
        false
    }
    /// Adapter-only page access: no safe backend receives a page pointer.
    pub(crate) fn pages(&self) -> (&[usize], usize, usize) {
        let l = self.lease();
        (&l.pages[..l.nr], l.offset, l.len)
    }
    fn transfer(
        &self,
        offset: usize,
        bytes: *mut u8,
        len: usize,
        write: bool,
    ) -> Result<(), BufferError> {
        let lease = self.lease();
        if offset > lease.len || len > lease.len - offset {
            return Err(TransferError::Invalid);
        }
        let mut at = lease.offset + offset;
        let mut copied = 0;
        while copied < len {
            let n = (4096 - at % 4096).min(len - copied);
            // SAFETY: The pinned page and both copy ranges are in bounds. C uses an
            // opaque copy compatible with concurrent guest accesses, never Rust loads.
            unsafe {
                sys::tio_c_page_copy(
                    lease.pages[at / 4096],
                    at % 4096,
                    bytes.add(copied),
                    n,
                    write,
                )
            };
            at += n;
            copied += n;
        }
        Ok(())
    }
}
impl KletBuf<Readable> {
    pub fn read_bytes(&self, offset: usize, destination: &mut [u8]) -> Result<(), BufferError> {
        self.transfer(offset, destination.as_mut_ptr(), destination.len(), false)
    }
}
impl KletBuf<Writable> {
    pub fn write_bytes(&self, offset: usize, source: &[u8]) -> Result<(), BufferError> {
        self.transfer(offset, source.as_ptr().cast_mut(), source.len(), true)
    }
}
// SAFETY: The descriptor is a padding-free byte array. Decode pins before granting
// access, rejects occupied slots and wrong access, and rollback drops all pins.
unsafe impl<A: Access> Message for KletBuf<A> {
    type Wire = [u8; 24];
    const DIGEST: u64 = crate::buffer_digest::<A>();
    fn encode(&self, _: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
        Err(TransferError::Unsupported)
    }
    fn decode(w: &Self::Wire, cx: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
        let paddr = u64::from_le_bytes(w[0..8].try_into().unwrap());
        let len = u64::from_le_bytes(w[8..16].try_into().unwrap());
        let index = u32::from_le_bytes(w[16..20].try_into().unwrap()) as usize;
        let access = u32::from_le_bytes(w[20..24].try_into().unwrap());
        if access != A::WIRE || len == 0 {
            return Err(TransferError::Invalid);
        }
        let q = cx.queue;
        let slot = q.slots.get(index).ok_or(TransferError::Invalid)?;
        let mut state = q.state.lock();
        match state.slots[index] {
            SlotState::Free => (),
            SlotState::Provisional => return Err(TransferError::Invalid), // repeated slot in one message
            _ => {
                state.blocked = true;
                return Err(TransferError::WouldBlock);
            }
        }
        // SAFETY: State lock plus Free proves no live wrapper can access these fields.
        let lease = unsafe { &mut *slot.lease.get() };
        let nr = q.instance.pin(paddr, len, q.max_pages, &mut lease.pages)?;
        lease.nr = nr;
        lease.offset = paddr as usize % 4096;
        lease.len = len as usize;
        lease.queue = Arc::into_raw(Arc::clone(q));
        state.slots[index] = SlotState::Provisional;
        Ok(Self {
            slot: NonNull::from(slot),
            access: PhantomData,
        })
    }
}
impl<A: Access> Drop for KletBuf<A> {
    fn drop(&mut self) {
        // SAFETY: One strong queue count was transferred into this unique wrapper.
        let (slot, queue) = unsafe { (self.slot.as_ref(), Arc::from_raw(self.lease().queue)) };
        {
            let mut state = queue.state.lock();
            // SAFETY: Drop has exclusive ownership of the lease; no borrowed copies remain.
            let lease = unsafe { &mut *slot.lease.get() };
            // SAFETY: Exactly nr successfully pinned pages belong to this lease.
            unsafe { sys::tio_c_unpin(lease.pages.as_ptr(), lease.nr) };
            lease.nr = 0;
            let status = &mut state.slots[slot.index as usize];
            if *status == SlotState::Provisional {
                *status = SlotState::Free; // Rejection: the image rolls back, no return record.
            } else {
                *status = SlotState::Returned; // Not reusable until POP acknowledges it.
                state.returns.push_back(slot.index);
                state.publish(&queue, BUFFER_RETURNED);
            }
        }
        // The last reference may free the queue; never drop it under its own lock.
        drop(queue);
    }
}
