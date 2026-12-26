// SPDX-License-Identifier: MPL-2.0

//! Safe TypedIO device policy.

#![no_std]
#![feature(allocator_ext)]
#![forbid(unsafe_code)]
extern crate alloc;
pub mod block;
pub mod ramdisk;
pub mod vsock;
