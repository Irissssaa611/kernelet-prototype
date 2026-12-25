// SPDX-License-Identifier: MPL-2.0

//! The CPU context of user mode and the floating-point state.

pub mod context;
// The host supplies calibration and FPU layout. Only the shared CPUID query
// is exposed to Asterinas.
#[allow(dead_code)]
pub mod cpuid;

mod fpu;
