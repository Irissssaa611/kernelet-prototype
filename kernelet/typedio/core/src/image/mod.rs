// SPDX-License-Identifier: MPL-2.0

//! Image-side devices, bounded queue ownership, and retained grant buffers.

mod buffer;
mod cursor;
mod endpoint;
mod queue;
mod tags;

pub use buffer::{KletBuf, Permits};
pub use endpoint::{Consumer, ConsumerReservation, PipeObserver, Producer, ProducerReservation};
pub use queue::*;

use crate::abi;

/// A transport failure, represented by its positive Linux errno.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TransportError(pub i32);
pub type DiscoverError = TransportError;
pub type OpenError = TransportError;
pub type CancelError = TransportError;
pub type BindError = TransportError;

/// Calls the raw service using operation-specific pointer and retention rules.
///
/// # Safety
/// Pointer arguments must address live initialized inputs or exclusive outputs
/// of the ABI-prescribed size. Lent frames must stay retained until returned.
/// OPEN_QUEUE and SUBMIT require task context with interrupts enabled.
unsafe fn service(op: u64, args: [u64; 4]) -> Result<u64, TransportError> {
    // SAFETY: The caller guarantees the operation-specific ABI requirements.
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

const _: () = {
    assert!(abi::OPEN_QUEUE == ostd::typed_io::OPEN_QUEUE);
    assert!(abi::SUBMIT == ostd::typed_io::SUBMIT);
    assert!(abi::IRQ_LINES == ostd::irq::IRQ_LINES);
};
