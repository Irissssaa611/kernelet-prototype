// SPDX-License-Identifier: MPL-2.0

//! Local operations on the running vCPU's virtual interrupt word.
//!
//! Only this carrier and the host redirecting it into an upcall can change
//! this word.
//! Each update is one x86 instruction without a `LOCK` prefix.

use core::arch::asm;

use crate::abi::VcpuRec;

/// Reads the depth and explicit mask together.
pub(super) fn state(rec: &VcpuRec) -> u32 {
    // SAFETY: the carrier owns the aligned word. An upcall may interrupt a read.
    unsafe { rec.irq_off.get().read_volatile() }
}

/// Returns the previous mask and depth as it takes one guard.
pub(super) fn increment(rec: &VcpuRec) -> u32 {
    let mut old = 1u32;
    // SAFETY: XADD reads and updates this carrier's word in one instruction.
    unsafe {
        asm!(
            "xadd dword ptr [{p} + {off}], {v:e}",
            p = in(reg) rec,
            off = const core::mem::offset_of!(VcpuRec, irq_off),
            v = inout(reg) old,
            options(nostack),
        );
    }
    old
}

macro_rules! local_update {
    ($name:ident, $op:literal) => {
        pub(super) fn $name(rec: &VcpuRec, value: u32) {
            // SAFETY: the word belongs to this vCPU. The default memory
            // clobber orders the protected accesses against the mask change.
            unsafe {
                asm!(
                    concat!($op, " dword ptr [{p} + {off}], {v:e}"),
                    p = in(reg) rec,
                    off = const core::mem::offset_of!(VcpuRec, irq_off),
                    v = in(reg) value,
                    options(nostack),
                );
            }
        }
    };
}

local_update!(subtract, "sub");
local_update!(set_bits, "or");
local_update!(keep_bits, "and");
local_update!(replace, "mov");
