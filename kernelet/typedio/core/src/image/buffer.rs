// SPDX-License-Identifier: MPL-2.0
//! Range validation and frame retention for image buffer capabilities.
use core::{marker::PhantomData, ops::Range};

use ostd::mm::{
    HasPaddr, HasSize, PAGE_SIZE, USegment,
    dma::{DmaCoherent, DmaDirection, DmaStream, FromAndToDevice, FromDevice, ToDevice},
};

use super::{DecodeCx, EncodeCx};
use crate::{Access, BufferError, Message, Readable, TransferError, Writable};

mod sealed {
    pub trait Sealed<A> {}
}
/// The sealed relation between a DMA direction and permitted host access.
pub trait Permits<A: Access>: DmaDirection + sealed::Sealed<A> {}
impl sealed::Sealed<Readable> for ToDevice {}
impl Permits<Readable> for ToDevice {}
impl sealed::Sealed<Writable> for FromDevice {}
impl Permits<Writable> for FromDevice {}
impl<A: Access> sealed::Sealed<A> for FromAndToDevice {}
impl<A: Access> Permits<A> for FromAndToDevice {}

/// A nonempty byte range backed by retained untyped grant frames.
/// Retention protects frame lifetime, not ownership of a pool suballocation.
pub struct KletBuf<A: Access> {
    pub(super) segment: USegment,
    offset: usize,
    len: usize,
    access: PhantomData<A>,
}
impl<A: Access> KletBuf<A> {
    pub fn new<D: Permits<A>>(
        dma: &DmaStream<D>,
        range: Range<usize>,
    ) -> Result<Self, BufferError> {
        Self::from_segment(dma.segment(), range)
    }
    pub fn from_coherent(dma: &DmaCoherent, range: Range<usize>) -> Result<Self, BufferError> {
        Self::from_segment(dma.segment(), range)
    }
    /// Lends an exact range of untyped storage, including exported BIO subranges.
    pub fn from_segment(segment: &USegment, range: Range<usize>) -> Result<Self, BufferError> {
        if range.start >= range.end || range.end > segment.size() {
            return Err(TransferError::Invalid);
        }
        let start = range.start / PAGE_SIZE * PAGE_SIZE;
        let end = range
            .end
            .checked_add(PAGE_SIZE - 1)
            .ok_or(TransferError::Invalid)?
            / PAGE_SIZE
            * PAGE_SIZE;
        Ok(Self {
            segment: segment.slice(&(start..end)),
            offset: range.start - start,
            len: range.len(),
            access: PhantomData,
        })
    }
    /// Lends an already retained covering segment without cloning its frames.
    ///
    /// The nonempty range must start in the first page and end in the last page.
    /// This accepts the exact covering storage exported by a BIO DMA slice.
    pub fn from_owned_segment(segment: USegment, range: Range<usize>) -> Result<Self, BufferError> {
        if range.start >= range.end
            || range.start >= PAGE_SIZE
            || range.end > segment.size()
            || segment.size() - range.end >= PAGE_SIZE
        {
            return Err(TransferError::Invalid);
        }
        Ok(Self {
            segment,
            offset: range.start,
            len: range.len(),
            access: PhantomData,
        })
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        false
    }
}
// SAFETY: Matches the host's padding-free descriptor and digest. Reservation
// retains all frames before publication; rejected transactions roll back slots.
unsafe impl<A: Access> Message for KletBuf<A> {
    type Wire = [u8; 24];
    const DIGEST: u64 = crate::buffer_digest::<A>();
    fn encode(&self, cx: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
        let slot = cx.reserve(&self.segment)?;
        let mut wire = [0; 24];
        wire[..8].copy_from_slice(&((self.segment.paddr() + self.offset) as u64).to_le_bytes());
        wire[8..16].copy_from_slice(&(self.len as u64).to_le_bytes());
        wire[16..20].copy_from_slice(&slot.to_le_bytes());
        wire[20..].copy_from_slice(&A::WIRE.to_le_bytes());
        Ok(wire)
    }
    fn decode(_: &Self::Wire, _: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
        Err(TransferError::Unsupported)
    }
}
