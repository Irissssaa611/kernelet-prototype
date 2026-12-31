// SPDX-License-Identifier: MPL-2.0

//! DMA mappings over retained untyped grant frames.
//! Host devices access coherent ordinary memory, so synchronization only validates ranges.

use core::{fmt::Debug, marker::PhantomData, ops::Range};

use super::{
    FrameAllocOptions, HasDaddr, HasPaddr, HasSize, Infallible, Split, USegment, VmReader,
    VmWriter,
    io::util::{HasVmReaderWriter, VmReaderWriterIdentity, VmReaderWriterResult},
};
use crate::{Error, Result};

/// [`DmaDirection`] limits the data flow direction of [`DmaStream`] and
/// prevents users from reading and writing to [`DmaStream`] unexpectedly.
pub trait DmaDirection: 'static + Debug + private::Sealed {
    /// Whether the CPU can read data from the device.
    const CAN_READ_FROM_DEVICE: bool;
    /// Whether the CPU can write data to the device.
    const CAN_WRITE_TO_DEVICE: bool;
}

mod private {
    pub trait Sealed {}
}

/// Data flows to the device.
///
/// From the perspective of the kernel, this memory region is writable.
#[derive(Debug)]
pub enum ToDevice {}

impl private::Sealed for ToDevice {}

impl DmaDirection for ToDevice {
    const CAN_READ_FROM_DEVICE: bool = false;
    const CAN_WRITE_TO_DEVICE: bool = true;
}

/// Data flows from the device.
///
/// From the perspective of the kernel, this memory region is read-only.
#[derive(Debug)]
pub enum FromDevice {}

impl private::Sealed for FromDevice {}

impl DmaDirection for FromDevice {
    const CAN_READ_FROM_DEVICE: bool = true;
    const CAN_WRITE_TO_DEVICE: bool = false;
}

/// Data flows both from and to the device.
#[derive(Debug)]
pub enum FromAndToDevice {}

impl private::Sealed for FromAndToDevice {}

impl DmaDirection for FromAndToDevice {
    const CAN_READ_FROM_DEVICE: bool = true;
    const CAN_WRITE_TO_DEVICE: bool = true;
}

/// A streaming mapping backed by untyped, reference-counted grant frames.
#[derive(Debug)]
pub struct DmaStream<D: DmaDirection = FromAndToDevice> {
    segment: USegment,
    direction: PhantomData<D>,
}

impl<D: DmaDirection> DmaStream<D> {
    /// Allocates zeroed storage.
    /// The coherence hint is immaterial for host CPU access.
    pub fn alloc(frames: usize, coherent: bool) -> Result<Self> {
        const { assert!(D::CAN_WRITE_TO_DEVICE) };
        let dma = Self::alloc_uninit(frames, coherent)?;
        dma.writer()?.fill_zeros(dma.size());
        Ok(dma)
    }

    /// Allocates uninitialized storage.
    pub fn alloc_uninit(frames: usize, coherent: bool) -> Result<Self> {
        Self::map(
            FrameAllocOptions::new()
                .zeroed(false)
                .alloc_segment(frames)?
                .into(),
            coherent,
        )
    }

    /// Retains a grant segment without copying its contents.
    pub fn map(segment: USegment, _coherent: bool) -> Result<Self> {
        Ok(Self {
            segment,
            direction: PhantomData,
        })
    }

    /// Returns the backing frames for a bounded cross-kernel lease.
    pub fn segment(&self) -> &USegment {
        &self.segment
    }

    /// Validates a range received from the host device.
    pub fn sync_from_device(&self, range: Range<usize>) -> Result<()> {
        const { assert!(D::CAN_READ_FROM_DEVICE) };
        self.check_range(range)
    }

    /// Validates a range sent to the host device.
    pub fn sync_to_device(&self, range: Range<usize>) -> Result<()> {
        const { assert!(D::CAN_WRITE_TO_DEVICE) };
        self.check_range(range)
    }

    fn check_range(&self, range: Range<usize>) -> Result<()> {
        if range.start > range.end || range.end > self.size() {
            return Err(Error::InvalidArgs);
        }
        Ok(())
    }
}

impl<D: DmaDirection> Split for DmaStream<D> {
    fn split(self, offset: usize) -> (Self, Self) {
        let (left, right) = self.segment.split(offset);
        (
            Self {
                segment: left,
                direction: PhantomData,
            },
            Self {
                segment: right,
                direction: PhantomData,
            },
        )
    }
}

impl<D: DmaDirection> HasSize for DmaStream<D> {
    fn size(&self) -> usize {
        self.segment.size()
    }
}

impl<D: DmaDirection> HasPaddr for DmaStream<D> {
    fn paddr(&self) -> usize {
        self.segment.paddr()
    }
}

impl<D: DmaDirection> HasDaddr for DmaStream<D> {
    fn daddr(&self) -> usize {
        self.paddr()
    }
}

impl<D: DmaDirection> HasVmReaderWriter for DmaStream<D> {
    type Types = VmReaderWriterResult;
    fn reader(&self) -> Result<VmReader<'_, Infallible>> {
        if !D::CAN_READ_FROM_DEVICE {
            return Err(Error::AccessDenied);
        }
        Ok(self.segment.reader())
    }

    fn writer(&self) -> Result<VmWriter<'_, Infallible>> {
        if !D::CAN_WRITE_TO_DEVICE {
            return Err(Error::AccessDenied);
        }
        Ok(self.segment.writer())
    }
}

/// Coherent DMA storage backed by untyped grant frames.
#[derive(Debug)]
pub struct DmaCoherent {
    segment: USegment,
}

impl DmaCoherent {
    /// Allocates zeroed storage.
    pub fn alloc(frames: usize, coherent: bool) -> Result<Self> {
        let dma = Self::alloc_uninit(frames, coherent)?;
        dma.writer().fill_zeros(dma.size());
        Ok(dma)
    }

    /// Allocates uninitialized storage.
    pub fn alloc_uninit(frames: usize, _coherent: bool) -> Result<Self> {
        Ok(Self {
            segment: FrameAllocOptions::new()
                .zeroed(false)
                .alloc_segment(frames)?
                .into(),
        })
    }

    /// Returns the backing frames for a bounded cross-kernel lease.
    pub fn segment(&self) -> &USegment {
        &self.segment
    }
}

impl Split for DmaCoherent {
    fn split(self, offset: usize) -> (Self, Self) {
        let (left, right) = self.segment.split(offset);
        (Self { segment: left }, Self { segment: right })
    }
}

impl HasSize for DmaCoherent {
    fn size(&self) -> usize {
        self.segment.size()
    }
}

impl HasPaddr for DmaCoherent {
    fn paddr(&self) -> usize {
        self.segment.paddr()
    }
}

impl HasDaddr for DmaCoherent {
    fn daddr(&self) -> usize {
        self.paddr()
    }
}

impl HasVmReaderWriter for DmaCoherent {
    type Types = VmReaderWriterIdentity;
    fn reader(&self) -> VmReader<'_, Infallible> {
        self.segment.reader()
    }

    fn writer(&self) -> VmWriter<'_, Infallible> {
        self.segment.writer()
    }
}
