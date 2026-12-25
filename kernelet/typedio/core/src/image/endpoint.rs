// SPDX-License-Identifier: MPL-2.0
//! Protocol-build placeholders until the Vsock image transport is integrated.
//! These uninhabited types never create or accept an endpoint capability.
use crate::{DecodeCx, EncodeCx, Message, TransferError};

pub enum Producer {}
pub enum Consumer {}
macro_rules! endpoint {
    ($name:ident, $producer:expr) => {
        // SAFETY: The wire and digest match the host endpoint descriptor.
        // Neither conversion accepts ownership until the pipe image half exists.
        unsafe impl Message for $name {
            type Wire = [u8; 8];
            const DIGEST: u64 = crate::abi::endpoint_digest($producer);
            fn encode(&self, _: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
                Err(TransferError::Unsupported)
            }
            fn decode(_: &Self::Wire, _: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
                Err(TransferError::Unsupported)
            }
        }
    };
}
endpoint!(Producer, true);
endpoint!(Consumer, false);
