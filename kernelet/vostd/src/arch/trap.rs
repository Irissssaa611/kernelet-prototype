// SPDX-License-Identifier: MPL-2.0

//! The raw user context, which is also the shape the endovisor copies to and
//! from `task_pt_regs(current)`.

use super::cpu::context::GeneralRegs;

/// Linux x86-64 user code and data selectors used by the carrier.
pub const USER_CS_VALUE: usize = 0x33;
pub const USER_SS_VALUE: usize = 0x2b;

/// The endovisor supplies the full trap frame in the image ABI.
pub(crate) type TrapFrame = RawUserContext;

/// Userspace context.
///
/// On bare metal the trailing fields are filled in by the trap handler from the
/// hardware. Here the endovisor fills them in from Linux's `struct pt_regs` and
/// its page-fault information. `fault_addr` is an addition to real OSTD's
/// layout, which reads CR2 instead.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawUserContext {
    pub(crate) general: GeneralRegs,
    pub(crate) trap_num: usize,
    pub(crate) error_code: usize,
    pub(crate) fault_addr: usize,
    pub(crate) fs_base: usize,
    pub(crate) gs_base: usize,
    pub(crate) fsindex: u16,
    pub(crate) gsindex: u16,
    pub(crate) pkru: u32,
}

impl Default for RawUserContext {
    fn default() -> Self {
        Self {
            general: GeneralRegs::default(),
            trap_num: 0,
            error_code: 0,
            fault_addr: 0,
            fs_base: 0,
            gs_base: 0,
            fsindex: 0,
            gsindex: 0,
            // Match Linux at exec: allow key 0 and disable access to keys 1–15
            // so existing threads do not gain access to keys allocated later.
            pkru: 0x5555_5554,
        }
    }
}

impl RawUserContext {
    /// Enters user mode and returns the reason it came back: 0 a system call,
    /// 1 an exception, 2 a user-mode event, 3 a kernel-mode event.
    #[inline(always)]
    pub(crate) fn run(&mut self) -> u64 {
        crate::sync::r2::assert_no_spin_lock("user_run");
        let reason;
        // SAFETY: The image ABI saves the continuation and all callee-saved
        // registers on this stack. The carrier resumes it with the same RSP
        // and the reason in RAX. The context stays exclusively borrowed until
        // then. Neither jump leaves a call outstanding across user execution.
        unsafe {
            core::arch::asm!(
                "lea rsi, [rip + 2f]",
                "jmp {entry}",
                "2:",
                "endbr64",
                entry = in(reg) crate::abi::svc().user_run,
                in("rdi") self,
                out("rsi") _,
                lateout("rax") reason,
                clobber_abi("C"),
            );
        }
        reason
    }
}
