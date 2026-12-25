// SPDX-License-Identifier: MPL-2.0
//! Image-side devices, bounded queue ownership, and retained grant buffers.
mod buffer;
mod endpoint;
pub use endpoint::{Consumer, ConsumerReservation, PipeObserver, Producer, ProducerReservation};
mod queue;

pub use buffer::{KletBuf, Permits};
pub use queue::*;

use crate::abi;

/// A transport failure, represented by its positive Linux errno.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TransportError(pub i32);
pub type DiscoverError = TransportError;
pub type OpenError = TransportError;
pub type CancelError = TransportError;
pub type BindError = TransportError;

fn service(op: u64, args: [u64; 4]) -> Result<u64, TransportError> {
    // SAFETY: This private wrapper is used only by the transport implementations,
    // which retain input/output storage and obey each operation's resource ABI.
    let result = unsafe { ostd::typed_io::service(op, args[0], args[1], args[2], args[3]) };
    if result < 0 {
        Err(TransportError((-result) as i32))
    } else {
        Ok(result as u64)
    }
}

fn digests<P: crate::Protocol>() -> abi::Digests {
    use crate::Message;
    abi::Digests {
        config: P::Config::DIGEST,
        request: P::Request::DIGEST,
        reply: P::Reply::DIGEST,
    }
}
