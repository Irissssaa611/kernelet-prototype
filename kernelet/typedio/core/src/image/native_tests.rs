// SPDX-License-Identifier: MPL-2.0

//! Native tests for image-side algorithms that need no vCPU services.
//! Run with rustc --edition=2024 --test core/src/image/native_tests.rs.

mod cursor;
mod tags;

#[path = "../../../../asterinas/typedio/block_limits.rs"]
mod block_limits;

#[path = "../../../../asterinas/typedio/irq_drain.rs"]
mod irq_drain;
