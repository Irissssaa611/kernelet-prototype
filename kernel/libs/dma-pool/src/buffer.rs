// SPDX-License-Identifier: MPL-2.0

use core::ops::Range;

use ostd::{
    Result,
    mm::{
        Daddr, HasDaddr, HasSize, Infallible, VmReader, VmWriter,
        dma::{DmaDirection, DmaStream},
        io::util::{HasVmReaderWriter, VmReaderWriterResult},
    },
};

use crate::{DmaArena, DmaSegment};

/// A DMA buffer, which is either directly allocated/mapped or comes from a pool.
#[derive(Debug)]
pub enum DmaBuffer<D: DmaDirection> {
    /// A DMA buffer that is directly allocated/mapped.
    Direct(DmaStream<D>),
    /// A DMA buffer that comes from a pool.
    Pooled(DmaSegment<D>),
    /// A large DMA buffer allocated from a shared arena.
    Arena(DmaArena<D>),
}

impl<D: DmaDirection> DmaBuffer<D> {
    /// Retains the frames covering an exact byte range for host I/O.
    ///
    /// The returned range is relative to the returned segment.
    /// The caller must also retain this buffer until I/O ends to prevent pool suballocation reuse.
    #[cfg(feature = "kernelet")]
    pub fn retained_range(
        &self,
        range: Range<usize>,
    ) -> Result<(ostd::mm::USegment, Range<usize>)> {
        use ostd::mm::PAGE_SIZE;
        if range.start >= range.end || range.end > self.size() {
            return Err(ostd::Error::InvalidArgs);
        }
        // Keep the pooled storage handle alive while borrowing its memory object.
        let pooled;
        let (segment, offset) = match self {
            Self::Direct(stream) => (stream.segment(), 0),
            Self::Pooled(segment) => {
                pooled = segment.storage();
                (pooled.mem_obj(), pooled.offset().start)
            }
            Self::Arena(arena) => arena.backing(),
        };
        let start = offset
            .checked_add(range.start)
            .ok_or(ostd::Error::InvalidArgs)?;
        let end = offset
            .checked_add(range.end)
            .ok_or(ostd::Error::InvalidArgs)?;
        let page_start = start - start % PAGE_SIZE;
        let page_end = end
            .checked_next_multiple_of(PAGE_SIZE)
            .ok_or(ostd::Error::InvalidArgs)?;
        if page_end > segment.size() {
            return Err(ostd::Error::InvalidArgs);
        }
        Ok((
            segment.slice(&(page_start..page_end)),
            start - page_start..end - page_start,
        ))
    }

    /// Synchronizes the streaming DMA mapping data from the device.
    pub fn sync_from_device(&self, byte_range: Range<usize>) -> Result<()> {
        match self {
            Self::Direct(stream) => stream.sync_from_device(byte_range),
            Self::Pooled(segment) => segment.sync_from_device(byte_range),
            Self::Arena(arena) => arena.sync_from_device(byte_range),
        }
    }

    /// Synchronizes the streaming DMA mapping data to the device.
    pub fn sync_to_device(&self, byte_range: Range<usize>) -> Result<()> {
        match self {
            Self::Direct(stream) => stream.sync_to_device(byte_range),
            Self::Pooled(segment) => segment.sync_to_device(byte_range),
            Self::Arena(arena) => arena.sync_to_device(byte_range),
        }
    }
}

impl<D: DmaDirection> HasDaddr for DmaBuffer<D> {
    fn daddr(&self) -> Daddr {
        match self {
            Self::Direct(stream) => stream.daddr(),
            Self::Pooled(segment) => segment.daddr(),
            Self::Arena(arena) => arena.daddr(),
        }
    }
}

impl<D: DmaDirection> HasSize for DmaBuffer<D> {
    fn size(&self) -> usize {
        match self {
            Self::Direct(stream) => stream.size(),
            Self::Pooled(segment) => segment.size(),
            Self::Arena(arena) => arena.size(),
        }
    }
}

impl<D: DmaDirection> HasVmReaderWriter for DmaBuffer<D> {
    type Types = VmReaderWriterResult;

    fn reader(&self) -> Result<VmReader<'_, Infallible>> {
        match self {
            Self::Direct(stream) => stream.reader(),
            Self::Pooled(segment) => segment.reader(),
            Self::Arena(arena) => arena.reader(),
        }
    }

    fn writer(&self) -> Result<VmWriter<'_, Infallible>> {
        match self {
            Self::Direct(stream) => stream.writer(),
            Self::Pooled(segment) => segment.writer(),
            Self::Arena(arena) => arena.writer(),
        }
    }
}
