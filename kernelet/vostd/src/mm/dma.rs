// SPDX-License-Identifier: MPL-2.0

//! DMA types used by generic block and memory interfaces. No device can
//! obtain a DMA mapping until the endovisor supplies a device backend.

use core::{convert::Infallible as Never, fmt::Debug, marker::PhantomData, ops::Range};

use super::{
    io::util::{HasVmReaderWriter, VmReaderWriterResult},
    HasDaddr, HasPaddr, HasSize, Infallible, USegment, VmReader, VmWriter,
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

/// A streaming mapping. The first kernelet profile cannot create one.
#[derive(Debug)]
pub struct DmaStream<D: DmaDirection = FromAndToDevice> {
    absent: Never,
    direction: PhantomData<D>,
}

impl<D: DmaDirection> DmaStream<D> {
    /// Returns an error because this sandbox has no DMA backend.
    pub fn alloc_uninit(_frames: usize, _coherent: bool) -> Result<Self> {
        Err(Error::AccessDenied)
    }

    /// Returns an error without exposing guest pages to a device.
    pub fn map(_segment: USegment, _coherent: bool) -> Result<Self> {
        Err(Error::AccessDenied)
    }

    /// Synchronizes bytes received from a device.
    pub fn sync_from_device(&self, _range: Range<usize>) -> Result<()> {
        match self.absent {}
    }

    /// Synchronizes bytes sent to a device.
    pub fn sync_to_device(&self, _range: Range<usize>) -> Result<()> {
        match self.absent {}
    }
}

impl<D: DmaDirection> HasSize for DmaStream<D> {
    fn size(&self) -> usize {
        match self.absent {}
    }
}

impl<D: DmaDirection> HasPaddr for DmaStream<D> {
    fn paddr(&self) -> usize {
        match self.absent {}
    }
}

impl<D: DmaDirection> HasDaddr for DmaStream<D> {
    fn daddr(&self) -> usize {
        match self.absent {}
    }
}

impl<D: DmaDirection> HasVmReaderWriter for DmaStream<D> {
    type Types = VmReaderWriterResult;
    fn reader(&self) -> Result<VmReader<'_, Infallible>> {
        match self.absent {}
    }
    fn writer(&self) -> Result<VmWriter<'_, Infallible>> {
        match self.absent {}
    }
}
