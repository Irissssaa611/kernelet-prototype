// SPDX-License-Identifier: MPL-2.0

//! Device protocols shared by image frontends and host backends.

#![no_std]
#![forbid(unsafe_code)]
#[cfg(any(feature = "host", feature = "image"))]
pub mod block;
pub mod vsock;
