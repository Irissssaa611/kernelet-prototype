// SPDX-License-Identifier: MPL-2.0

//! The saved x86 trap frame and the endovisor's user-mode ABI.

use alloc::boxed::Box;
use core::{
    cell::{Cell, UnsafeCell},
    pin::Pin,
};

use super::cpu::context::{CpuException, GeneralRegs};
use crate::{abi::Upcall, mm::fault};

/// Linux x86-64 user code and data selectors used by the carrier.
pub const USER_CS_VALUE: usize = 0x33;
pub const USER_SS_VALUE: usize = 0x2b;

const RFLAGS_IF: usize = 1 << 9;
const RFLAGS_FIXED_1: usize = 1 << 1;

/// The same fields as OSTD's x86 trap frame, with the general registers
/// ordered as Linux saves them on the carrier stack.
#[allow(missing_docs)]
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TrapFrame {
    pub general: GeneralRegs,
    pub trap_num: usize,
    pub error_code: usize,
    pub rip: usize,
    pub cs: usize,
    pub rflags: usize,
    pub rsp: usize,
    pub ss: usize,
}

impl fault::TrapFrameApi for TrapFrame {
    fn set_instruction_pointer(&mut self, ip: usize) {
        self.rip = ip;
    }

    fn instruction_pointer(&self) -> usize {
        self.rip
    }
}

/// The interrupted task owns this frame even if resolving the fault blocks.
pub(crate) fn handle_kernel_page_fault(general: GeneralRegs, info: Upcall) -> usize {
    let mut frame = TrapFrame {
        general,
        trap_num: info.vector as usize,
        error_code: info.error_code,
        rip: info.ip,
        cs: info.cs as usize,
        rflags: info.flags,
        rsp: info.sp,
        ss: info.ss as usize,
    };
    let exception = CpuException::new(frame.trap_num, frame.error_code, info.addr).unwrap();
    fault::handle_user_page_fault(&mut frame, &exception, info.addr);
    frame.rip
}

/// The portion of Linux x86-64 `pt_regs` used during a syscall.
/// Never expose a reference into this frame across a scheduling point.
#[repr(C)]
struct SyscallFrame {
    general: GeneralRegs,
    orig_ax: usize,
    rip: usize,
    cs: usize,
    rflags: usize,
    rsp: usize,
}

/// Host state outside the architectural trap frame.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub(super) struct ExtraState {
    pub fault_addr: usize,
    pub fs_base: usize,
    pub gs_base: usize,
    pub fsindex: u16,
    pub gsindex: u16,
}

/// Image ABI shared with `struct klet_user_ctx`.
#[repr(C)]
pub(super) struct RawUserContext {
    pub frame: UnsafeCell<TrapFrame>,
    // Points to the common prefix of the saved frame or the carrier frame.
    gp_regs: Cell<*mut GeneralRegs>,
    pub extra: UnsafeCell<ExtraState>,
}

// The scheduler retains the address across moves of the outer UserContext.
impl !Unpin for RawUserContext {}

const _: () = {
    assert!(size_of::<GeneralRegs>() == 15 * 8);
    assert!(core::mem::offset_of!(GeneralRegs, rax) == 10 * 8);
    assert!(size_of::<RawUserContext>() == 224);
    assert!(core::mem::offset_of!(RawUserContext, gp_regs) == 22 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, rip) == 16 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, rflags) == 18 * 8);
    assert!(core::mem::offset_of!(SyscallFrame, rsp) == 19 * 8);
};

// The return registers have different offsets in the two frame layouts.
macro_rules! return_register_ptr {
    ($field:ident) => {
        #[inline(always)]
        pub(super) fn $field(&self) -> *mut usize {
            // SAFETY: gp_regs points to the start of the selected frame.
            unsafe {
                if self.is_saved() {
                    &raw mut (*self.frame.get()).$field
                } else {
                    &raw mut (*self.gp_regs.get().cast::<SyscallFrame>()).$field
                }
            }
        }
    };
}

impl RawUserContext {
    pub(super) fn new() -> Pin<Box<Self>> {
        Self::from_parts(
            TrapFrame {
                cs: USER_CS_VALUE,
                ss: USER_SS_VALUE,
                rflags: RFLAGS_IF | RFLAGS_FIXED_1,
                ..TrapFrame::default()
            },
            ExtraState {
                fault_addr: 0,
                fs_base: 0,
                gs_base: 0,
                fsindex: 0,
                gsindex: 0,
            },
        )
    }

    pub(super) fn from_parts(frame: TrapFrame, extra: ExtraState) -> Pin<Box<Self>> {
        let ctx = Box::pin(Self {
            frame: UnsafeCell::new(frame),
            gp_regs: Cell::new(core::ptr::null_mut()),
            extra: UnsafeCell::new(extra),
        });
        ctx.gp_regs.set(ctx.frame.get().cast());
        ctx
    }

    #[inline(always)]
    pub(super) fn general(&self) -> *mut GeneralRegs {
        self.gp_regs.get()
    }

    return_register_ptr!(rip);
    return_register_ptr!(rsp);
    return_register_ptr!(rflags);

    #[inline(always)]
    pub(super) fn is_saved(&self) -> bool {
        self.gp_regs.get() == self.frame.get().cast()
    }

    /// Copies a borrowed syscall frame into task-owned storage.
    pub(super) fn save(&self) {
        if self.is_saved() {
            return;
        }
        let dst = self.frame.get();
        let src = self.gp_regs.replace(dst.cast()).cast::<SyscallFrame>();
        // SAFETY: only this task can access the live carrier frame.
        // Borrowing the saved registers always detaches the frame first.
        unsafe {
            (*dst).general = (*src).general;
            (*dst).rip = (*src).rip;
            (*dst).rsp = (*src).rsp;
            (*dst).rflags = (*src).rflags;
        }
    }

    /// Enters user mode and returns the reason it came back: 0 a system call,
    /// 1 an exception, 2 a user-mode event, 3 a kernel-mode event.
    ///
    /// # Safety
    ///
    /// The caller must own the context exclusively and keep guest interrupts
    /// masked until the returned frame is registered on this vCPU.
    #[inline(always)]
    pub(super) unsafe fn run(&self) -> u64 {
        crate::sync::r2::assert_no_spin_lock("user_run");
        crate::task::preempt::cpu_local::assert_user_entry();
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
