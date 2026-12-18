// SPDX-License-Identifier: MPL-2.0

//! Contiguous runs of frames.

use core::{marker::PhantomData, ops::Range};

use super::{AnyFrameMeta, Frame, allocator};
use crate::mm::{
    HasPaddr, HasSize, PAGE_SIZE, Paddr,
    io::{Infallible, VmReader, VmWriter},
    paddr_to_vaddr,
};

/// A contiguous run of frames of the grant; holds one reference on each.
pub struct Segment<M: AnyFrameMeta + ?Sized = ()> {
    range: Range<Paddr>,
    _marker: PhantomData<M>,
}

impl<M: AnyFrameMeta + ?Sized> core::fmt::Debug for Segment<M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("Segment").field(&self.range).finish()
    }
}

/// A contiguous run of untyped frames.
pub type USegment = Segment<dyn super::untyped::AnyUFrameMeta>;

impl<M: AnyFrameMeta + ?Sized> Segment<M> {
    pub(super) fn from_range(range: Range<Paddr>) -> Self {
        Self {
            range,
            _marker: PhantomData,
        }
    }
}

impl<M: AnyFrameMeta + ?Sized> From<Frame<M>> for Segment<M> {
    fn from(frame: Frame<M>) -> Self {
        let addr = frame.into_raw();
        Self::from_range(addr..addr + PAGE_SIZE)
    }
}

impl<M: AnyFrameMeta + ?Sized> Clone for Segment<M> {
    fn clone(&self) -> Self {
        for addr in self.range.clone().step_by(PAGE_SIZE) {
            allocator::inc_ref(addr);
        }
        Self::from_range(self.range.clone())
    }
}

impl<M: super::untyped::AnyUFrameMeta> From<Segment<M>> for USegment {
    fn from(value: Segment<M>) -> Self {
        let range = value.range.clone();
        // Transfer the segment's existing frame references to the erased handle.
        core::mem::forget(value);
        Self::from_range(range)
    }
}

impl<M: AnyFrameMeta + ?Sized> HasPaddr for Segment<M> {
    fn paddr(&self) -> Paddr {
        self.range.start
    }
}

impl<M: AnyFrameMeta + ?Sized> HasSize for Segment<M> {
    fn size(&self) -> usize {
        self.range.end - self.range.start
    }
}

impl<M: AnyFrameMeta + ?Sized> Iterator for Segment<M> {
    type Item = Frame<M>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.range.start < self.range.end {
            // The segment's reference on this frame becomes the handle's.
            let frame = Frame::<M>::from_raw_unchecked(self.range.start);
            self.range.start += PAGE_SIZE;
            Some(frame)
        } else {
            None
        }
    }
}

impl<M: AnyFrameMeta + ?Sized> Drop for Segment<M> {
    fn drop(&mut self) {
        let mut p = self.range.start;
        while p < self.range.end {
            // SAFETY: the segment owns one reference per frame in this range.
            unsafe { allocator::dec_ref(p) };
            p += PAGE_SIZE;
        }
    }
}

impl<M: super::untyped::AnyUFrameMeta + ?Sized> super::super::io::util::HasVmReaderWriter
    for Segment<M>
{
    type Types = super::super::io::util::VmReaderWriterIdentity;

    fn reader(&self) -> VmReader<'_, Infallible> {
        // SAFETY: The segment holds the entire contiguous range.
        unsafe { VmReader::from_kernel_range(paddr_to_vaddr(self.paddr()), self.size()) }
    }

    fn writer(&self) -> VmWriter<'_, Infallible> {
        // SAFETY: The segment owns references to each untyped frame in the range.
        unsafe { VmWriter::from_kernel_range(paddr_to_vaddr(self.paddr()), self.size()) }
    }
}
