// SPDX-License-Identifier: MPL-2.0

//! Typed messages and the shared TypedIO service ABI.

#![no_std]
#![feature(array_try_from_fn)]
#![cfg_attr(any(feature = "host", feature = "image"), feature(allocator_ext))]

extern crate alloc;
extern crate self as typed_io;

#[cfg(all(feature = "host", feature = "image"))]
compile_error!("TypedIO host and image features are mutually exclusive");

pub mod abi;
mod message;
pub use message::*;
pub use typed_io_derive::Message;

#[cfg(feature = "host")]
pub mod host;
#[cfg(feature = "host")]
pub use host::{Consumer, DecodeCx, EncodeCx, KletBuf, PipeControl, Producer};
#[cfg(feature = "image")]
pub mod image;
#[cfg(feature = "image")]
pub use image::{
    BindError, CancelError, Completion, Consumer, ConsumerReservation, DecodeCx, Device,
    DiscoverError, EncodeCx, KletBuf, OpenError, Permits, PipeObserver, Producer,
    ProducerReservation, Queue, QueueOptions, RequestId, RequestTag, SubmitError, TransportError,
    discover,
};
#[cfg(not(any(feature = "host", feature = "image")))]
#[derive(Default)]
pub struct EncodeCx<'a>(core::marker::PhantomData<&'a ()>);
#[cfg(not(any(feature = "host", feature = "image")))]
#[derive(Default)]
pub struct DecodeCx<'a>(core::marker::PhantomData<&'a ()>);

mod sealed {
    pub trait Sealed {}
}

pub trait Access: sealed::Sealed + Send + Sync + 'static {
    const WIRE: u32;
}

pub enum Readable {}
pub enum Writable {}
impl sealed::Sealed for Readable {}
impl sealed::Sealed for Writable {}
impl Access for Readable {
    const WIRE: u32 = abi::ACCESS_READ;
}

impl Access for Writable {
    const WIRE: u32 = abi::ACCESS_WRITE;
}

// Shared buffer digest used by both transport halves.
pub use abi::buffer_digest;
