// SPDX-License-Identifier: MPL-2.0

//! CPU execution context control.

use alloc::boxed::Box;
use core::{pin::Pin, ptr};

use crate::{
    abi::{KLET_RUN_EXCEPTION, KLET_RUN_KERNEL_EVENT, KLET_RUN_SYSCALL, KLET_RUN_USER_EVENT},
    arch::trap::{ExtraState, RawUserContext, TrapFrame},
    irq::DisabledLocalIrqGuard,
    mm::Vaddr,
    user::{ReturnReason, UserContextApi, UserContextApiInternal, UserModeHooks},
};

/// Status flags the host can restore for an x86 user thread.
pub const USER_MODIFIABLE_RFLAGS: usize = (1 << 0)
    | (1 << 2)
    | (1 << 4)
    | (1 << 6)
    | (1 << 7)
    | (1 << 8)
    | (1 << 10)
    | (1 << 11)
    | (1 << 16) // RF
    | (1 << 18); // AC

crate::cpu_local_cell! {
    // The pre-user hook loads the FPU and immediately calls run with
    // virtual IRQs masked, so this fault cannot migrate to another tenant.
    pub(super) static FPU_FAULT: bool = false;
    static USER_FS: FsBase = FsBase::new(0);
    static USER_GS: GsBase = GsBase::new(0);
}

#[inline]
fn tls_live() -> bool {
    crate::vcpu::vrec()
        .tls_live
        .load(core::sync::atomic::Ordering::Relaxed)
        != 0
}

// Read a single snapshot while pinned to the carrier. Import both bases
// before overwriting either half of the CPU-local state.
fn import_tls(guard: &DisabledLocalIrqGuard) {
    if tls_live() {
        // SAFETY:
        // 1. `guard` keeps virtual interrupts masked on this vCPU.
        // 2. `tls_live()` confirms that the carrier holds this thread's TLS.
        // 3. The image requires `KLET_BOOT_DEFER_TLS`, so the host provides
        //    this service and the matching GS slot in the vCPU record.
        let fs = unsafe { (crate::abi::svc().tls_base)() };
        let gs = crate::vcpu::vrec()
            .tls_gs
            .load(core::sync::atomic::Ordering::Relaxed);
        USER_FS.store_with(guard, FsBase::new(fs as usize));
        USER_GS.store_with(guard, GsBase::new(gs as usize));
        crate::vcpu::vrec()
            .tls_live
            .store(0, core::sync::atomic::Ordering::Relaxed);
    }
}

/// User FS base of a guest thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct FsBase {
    base: usize,
    selector: u16,
}

impl FsBase {
    pub const fn new(addr: usize) -> Self {
        Self {
            base: addr,
            selector: 0,
        }
    }
    pub fn addr(&self) -> usize {
        self.base
    }
    pub fn save(&mut self) {
        let guard = crate::irq::disable_local();
        import_tls(&guard);
        *self = USER_FS.load_with(&guard);
    }
    pub fn load(&self) {
        let guard = crate::irq::disable_local();
        import_tls(&guard);
        USER_FS.store_with(&guard, *self);
    }
}

/// User GS base of a guest thread.
/// The host manages its own kernel GS.
#[derive(Clone, Copy, Debug, Default)]
pub struct GsBase {
    base: usize,
    selector: u16,
}

impl GsBase {
    pub const fn new(addr: usize) -> Self {
        Self {
            base: addr,
            selector: 0,
        }
    }
    pub fn addr(&self) -> usize {
        self.base
    }
    pub fn save(&mut self, guard: &crate::irq::DisabledLocalIrqGuard) {
        import_tls(guard);
        *self = USER_GS.load_with(guard);
    }
    pub fn load(&self, guard: &crate::irq::DisabledLocalIrqGuard) {
        import_tls(guard);
        USER_GS.store_with(guard, *self);
    }
}

/// Userspace CPU context, including general-purpose registers and exception
/// information.
///
/// The current thread's FS and GS state can remain on the vCPU.
/// A kernel multiplexing user threads must save that state before switching
/// away and restore it in [`UserModeHooks::pre_user_run`] before user entry.
/// A trap may be handled without returning to the user loop's callback.
///
/// A running context belongs to one task.
/// Use [`Self::snapshot`] to transfer register values to a new task or a debugger.
pub struct UserContext {
    // The callback may move or replace the context (e.g. exec). Keep the
    // registered frame at a stable address independently of that borrow.
    user_context: Pin<Box<RawUserContext>>,
    exception: Option<CpuException>,
    return_reason: u64,
}

impl !Send for UserContext {}
impl !Sync for UserContext {}

impl Default for UserContext {
    fn default() -> Self {
        Self {
            user_context: RawUserContext::new(),
            exception: None,
            return_reason: 0,
        }
    }
}

impl Drop for UserContext {
    fn drop(&mut self) {
        // A callback can replace the running context or drop an unrelated
        // one. Only revoke our own registration before freeing the frame.
        let guard = crate::irq::disable_local();
        if ACTIVE_FRAME.load_with(&guard) == ptr::from_ref(&*self.user_context).addr() {
            ACTIVE_FRAME.store_with(&guard, 0);
        }
    }
}

/// An independent register snapshot that can be transferred between tasks.
#[derive(Clone, Debug)]
pub struct SavedUserContext {
    frame: TrapFrame,
    extra: ExtraState,
    exception: Option<CpuException>,
    return_reason: u64,
}

impl From<SavedUserContext> for UserContext {
    fn from(saved: SavedUserContext) -> Self {
        Self {
            user_context: RawUserContext::from_parts(saved.frame, saved.extra),
            exception: saved.exception,
            return_reason: saved.return_reason,
        }
    }
}

/// General registers excluding RSP, in Linux x86-64 `pt_regs` order.
#[allow(missing_docs)]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GeneralRegs {
    pub r15: usize,
    pub r14: usize,
    pub r13: usize,
    pub r12: usize,
    pub rbp: usize,
    pub rbx: usize,
    pub r11: usize,
    pub r10: usize,
    pub r9: usize,
    pub r8: usize,
    pub rax: usize,
    pub rcx: usize,
    pub rdx: usize,
    pub rsi: usize,
    pub rdi: usize,
}

crate::cpu_local_cell! {
    // Non-owning pointer to the pinned frame registered by UserContext::run.
    static ACTIVE_FRAME: usize = 0;
}

/// Reports whether this vCPU has a registered user frame.
#[cfg(feature = "test-syscall-frame")]
pub fn has_active_user_frame() -> bool {
    ACTIVE_FRAME.load() != 0
}

/// Saves the current task's borrowed syscall frame before a task switch.
pub(crate) fn save_current_frame(guard: &DisabledLocalIrqGuard) {
    let addr = ACTIVE_FRAME.load_with(guard);
    if addr == 0 {
        return;
    }
    ACTIVE_FRAME.store_with(guard, 0);
    // SAFETY: the frame is pinned until UserContext::drop revokes the
    // registration. Switches always clear the slot before task migration.
    let ctx = unsafe { &*ptr::with_exposed_provenance::<RawUserContext>(addr) };
    ctx.save();
}

impl Clone for UserContext {
    fn clone(&self) -> Self {
        self.snapshot().into()
    }
}

impl core::fmt::Debug for UserContext {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UserContext")
            .field("trap_frame", &self.as_trap_frame())
            .field("exception", &self.exception)
            .field("return_reason", &self.return_reason)
            .finish()
    }
}

/// Architectural CPU exceptions.
///
/// The same shape as real OSTD's, with the variants vOSTD can
/// produce. `PageFault` carries [`RawPageFaultInfo`] exactly as it does there;
/// the one difference is where the address comes from. On bare metal OSTD reads
/// CR2 in its own trap handler; here the endovisor has the address from Linux's
/// `struct vm_fault` (or from the signal's `si_addr`) and passes it across the
/// image ABI in `ExtraState::fault_addr`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CpuException {
    ///  0 - #DE  Divide-by-zero error.
    DivisionError,
    ///  1 - #DB  Debug.
    Debug,
    ///  3 - #BP  Breakpoint (INT3).
    BreakPoint,
    ///  4 - #OF  Overflow.
    Overflow,
    ///  5 - #BR  Bound-range exceeded.
    BoundRangeExceeded,
    ///  6 - #UD  Invalid or undefined opcode.
    InvalidOpcode,
    ///  7 - #NM  Device not available (FPU/MMX/SSE disabled).
    DeviceNotAvailable,
    /// 12 - #SS stack segment fault.
    StackSegmentFault(Option<SelectorErrorCode>),
    /// 13 - #GP  General protection fault.
    GeneralProtectionFault(Option<SelectorErrorCode>),
    /// 14 - #PF  Page fault.
    PageFault(RawPageFaultInfo),
    /// 16 - #MF  x87 floating-point exception.
    X87FloatingPointException,
    /// 17 - #AC  Alignment check.
    AlignmentCheck,
    /// 19 - #XM / #XF  SIMD/FPU floating-point exception.
    SIMDFloatingPointException,
    /// Catch-all for reserved or undefined vector numbers.
    Reserved,
}

impl CpuException {
    pub(crate) fn new(trap_num: usize, error_code: usize, fault_addr: Vaddr) -> Option<Self> {
        let exception = match trap_num {
            0 => Self::DivisionError,
            1 => Self::Debug,
            3 => Self::BreakPoint,
            4 => Self::Overflow,
            5 => Self::BoundRangeExceeded,
            6 => Self::InvalidOpcode,
            7 => Self::DeviceNotAvailable,
            12 => {
                Self::StackSegmentFault((error_code != 0).then_some(SelectorErrorCode(error_code)))
            }
            13 => {
                let error_code = if error_code == 0 {
                    None
                } else {
                    Some(SelectorErrorCode(error_code))
                };
                Self::GeneralProtectionFault(error_code)
            }
            14 => Self::PageFault(RawPageFaultInfo {
                error_code: PageFaultErrorCode::from_bits_truncate(error_code),
                addr: fault_addr,
            }),
            16 => Self::X87FloatingPointException,
            17 => Self::AlignmentCheck,
            19 => Self::SIMDFloatingPointException,
            2 | 8..=11 | 15 | 18 | 20..=31 => Self::Reserved,
            _ => return None,
        };

        Some(exception)
    }
}

/// Selector error code.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct SelectorErrorCode(usize);

/// Architecture-specific data reported with a page-fault exception.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawPageFaultInfo {
    /// The error code for this page fault.
    pub error_code: PageFaultErrorCode,
    /// The linear (virtual) address that triggered the fault.
    pub addr: Vaddr,
}

/// Page fault error code, following the Intel manual.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PageFaultErrorCode(usize);

#[allow(dead_code)]
impl PageFaultErrorCode {
    /// 0 if no translation for the linear address.
    pub const PRESENT: Self = Self(1 << 0);
    /// 1 if the access was a write.
    pub const WRITE: Self = Self(1 << 1);
    /// 1 if the access was a user-mode access.
    pub const USER: Self = Self(1 << 2);
    /// 1 if a reserved bit was set.
    pub const RESERVED: Self = Self(1 << 3);
    /// 1 if the access was an instruction fetch.
    pub const INSTRUCTION: Self = Self(1 << 4);
    /// 1 if a protection key disallowed the access.
    pub const PROTECTION: Self = Self(1 << 5);
    /// 1 if the access was a shadow-stack access.
    pub const SHADOW_STACK: Self = Self(1 << 6);

    /// The raw bits.
    pub const fn bits(&self) -> usize {
        self.0
    }

    /// Keeps only the bits this type defines.
    pub const fn from_bits_truncate(bits: usize) -> Self {
        Self(bits & 0x7f)
    }

    /// Whether all the flags in `other` are set.
    pub const fn contains(&self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl core::ops::BitOr for PageFaultErrorCode {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl UserContext {
    /// Makes an independent copy of the user trap frame and stored exception state.
    ///
    /// Callers must save live FS, GS, and floating-point state separately.
    pub fn snapshot(&self) -> SavedUserContext {
        // SAFETY: only run, which needs an exclusive borrow, updates extra.
        let mut extra = unsafe { *self.user_context.extra.get() };
        if self.return_reason != KLET_RUN_EXCEPTION {
            extra.fault_addr = 0;
        }
        SavedUserContext {
            frame: self.as_trap_frame(),
            extra,
            exception: self.exception,
            return_reason: self.return_reason,
        }
    }

    /// Restores a snapshot in place, preserving the pinned frame allocation.
    ///
    /// Callers must restore live FS, GS, and floating-point state separately.
    pub fn restore(&mut self, saved: SavedUserContext) {
        self.materialize();
        // SAFETY: the frame is detached and this context is exclusively borrowed.
        unsafe {
            *self.user_context.frame.get() = saved.frame;
            *self.user_context.extra.get() = saved.extra;
        }
        self.exception = saved.exception;
        self.return_reason = saved.return_reason;
    }

    /// Returns a reference to the task's own general registers.
    pub fn general_regs(&self) -> &GeneralRegs {
        self.materialize();
        // SAFETY: a saved frame stays detached until the next exclusive run.
        unsafe { &(*self.user_context.frame.get()).general }
    }

    /// Returns a mutable reference to the task's own general registers.
    pub fn general_regs_mut(&mut self) -> &mut GeneralRegs {
        self.materialize();
        // SAFETY: the frame is detached and this context is exclusively borrowed.
        unsafe { &mut (*self.user_context.frame.get()).general }
    }

    /// Takes the CPU exception out.
    pub fn take_exception(&mut self) -> Option<CpuException> {
        self.exception.take()
    }

    fn materialize(&self) {
        if !self.user_context.is_saved() {
            save_current_frame(&crate::irq::disable_local());
        }
    }
}

impl UserContextApiInternal for UserContext {
    #[inline(always)]
    fn run(&mut self, guard: &DisabledLocalIrqGuard) {
        if FPU_FAULT.load_with(guard) {
            FPU_FAULT.store_with(guard, false);
            // Report a user #GP through the normal exception path. No faulting
            // restore instruction or user instruction has executed.
            self.materialize();
            // SAFETY: The frame is detached and exclusively borrowed.
            unsafe {
                (*self.user_context.frame.get()).trap_num = 13;
                (*self.user_context.frame.get()).error_code = 0;
                (*self.user_context.extra.get()).fault_addr = 0;
            }
            self.return_reason = KLET_RUN_EXCEPTION;
            return;
        }
        let ctx = &*self.user_context;
        // A live frame is already registered here. A task switch always
        // detaches it, and UserContext cannot be sent to a different task.
        if ctx.is_saved() {
            save_current_frame(guard);
            ACTIVE_FRAME.store_with(guard, ptr::from_ref(ctx).expose_provenance());
        }
        // SAFETY: the caller exclusively borrows the UserContext and keeps
        // virtual interrupts masked throughout the endovisor handoff.
        unsafe {
            let extra = ctx.extra.get();
            if !tls_live() {
                let fs = USER_FS.load_with(guard);
                let gs = USER_GS.load_with(guard);
                (*extra).fs_base = fs.base;
                (*extra).fsindex = fs.selector;
                (*extra).gs_base = gs.base;
                (*extra).gsindex = gs.selector;
            }
            self.return_reason = ctx.run();
            if tls_live() {
                return;
            }
            USER_FS.store_with(
                guard,
                FsBase {
                    base: (*extra).fs_base,
                    selector: (*extra).fsindex,
                },
            );
            USER_GS.store_with(
                guard,
                GsBase {
                    base: (*extra).gs_base,
                    selector: (*extra).gsindex,
                },
            );
        }
    }

    fn handle_trap<H: UserModeHooks>(
        &mut self,
        hooks: &H,
        guard: DisabledLocalIrqGuard,
    ) -> Option<ReturnReason> {
        match self.return_reason {
            KLET_RUN_SYSCALL => {
                // SAFETY: run checked the sole guard after the user hook. The carrier
                // resumes this continuation with IRQs still masked. No guest code
                // outside vOSTD runs before this arm consumes that same guard.
                unsafe { crate::task::preempt::cpu_local::consume_user_irq_guard(guard) };
                Some(ReturnReason::UserSyscall)
            }
            KLET_RUN_EXCEPTION => {
                let frame = self.as_trap_frame();
                // SAFETY: run finished and we exclusively own the context.
                let fault_addr = unsafe { (*self.user_context.extra.get()).fault_addr };
                self.exception = CpuException::new(frame.trap_num, frame.error_code, fault_addr);
                Some(ReturnReason::UserException)
            }
            KLET_RUN_USER_EVENT | KLET_RUN_KERNEL_EVENT => {
                // Attribute pending ticks before unmasking can drain them in kernel mode.
                let level = if self.return_reason == KLET_RUN_USER_EVENT {
                    crate::cpu::PrivilegeLevel::User
                } else {
                    crate::cpu::PrivilegeLevel::Kernel
                };
                crate::vcpu::deliver_no_switch(level);
                drop(guard);
                hooks
                    .has_kernel_event()
                    .then_some(ReturnReason::KernelEvent)
            }
            reason => panic!("unexpected user_run return value {reason}"),
        }
    }

    fn as_trap_frame(&self) -> TrapFrame {
        self.materialize();
        // SAFETY: the frame is detached and shared reads cannot change it.
        let mut frame = unsafe { *self.user_context.frame.get() };
        // A syscall borrows the carrier frame without updating the saved
        // exception fields. Keep stale values out of snapshots and Debug.
        if self.return_reason != KLET_RUN_EXCEPTION {
            frame.trap_num = 0;
            frame.error_code = 0;
        }
        frame
    }
}

impl UserContextApi for UserContext {
    fn set_instruction_pointer(&mut self, ip: usize) {
        self.set_rip(ip);
    }

    fn instruction_pointer(&self) -> usize {
        self.rip()
    }

    fn set_stack_pointer(&mut self, sp: usize) {
        self.set_rsp(sp)
    }

    fn stack_pointer(&self) -> usize {
        self.rsp()
    }
}

macro_rules! register_ptr {
    ($ctx:expr, $field:ident, general) => {{ &raw mut (*$ctx.general()).$field }};
    ($ctx:expr, $field:ident) => {{ $ctx.$field() }};
}

macro_rules! rflags_setter {
    () => {
        /// Sets the bits of RFLAGS that a user thread may modify.
        pub fn set_rflags(&mut self, value: usize) {
            self.write_rflags(
                (self.rflags() & !USER_MODIFIABLE_RFLAGS) | (value & USER_MODIFIABLE_RFLAGS),
            );
        }
    };
}

macro_rules! cpu_context_impl_getter_setter {
    ( $( [ $field:ident, $vis:vis $setter_name:ident $(, $prefix:ident)?] ),*) => {
        impl SavedUserContext {
            rflags_setter!();

            $(
                #[doc = concat!("Gets the saved value of `", stringify!($field), "`.")]
                pub fn $field(&self) -> usize {
                    self.frame.$($prefix.)?$field
                }

                #[doc = concat!("Sets the saved value of `", stringify!($field), "`.")]
                $vis fn $setter_name(&mut self, value: usize) {
                    self.frame.$($prefix.)?$field = value;
                }
            )*
        }

        impl UserContext {
            rflags_setter!();

            $(
                #[doc = concat!("Gets the value of `", stringify!($field), "`.")]
                #[inline(always)]
                pub fn $field(&self) -> usize {
                    // SAFETY: the selected frame belongs to this task and no
                    // guest scheduling point intervenes before the load.
                    unsafe { *register_ptr!(self.user_context, $field $(, $prefix)?) }
                }

                #[doc = concat!("Sets the value of `", stringify!($field), "`.")]
                #[inline(always)]
                $vis fn $setter_name(&mut self, $field: usize) {
                    // SAFETY: the exclusive context owns the selected field.
                    // No guest scheduling point intervenes before the store.
                    unsafe { *register_ptr!(self.user_context, $field $(, $prefix)?) = $field }
                }
            )*
        }
    };
}

cpu_context_impl_getter_setter!(
    [rax, pub set_rax, general],
    [rbx, pub set_rbx, general],
    [rcx, pub set_rcx, general],
    [rdx, pub set_rdx, general],
    [rsi, pub set_rsi, general],
    [rdi, pub set_rdi, general],
    [rbp, pub set_rbp, general],
    [rsp, pub set_rsp],
    [r8, pub set_r8, general],
    [r9, pub set_r9, general],
    [r10, pub set_r10, general],
    [r11, pub set_r11, general],
    [r12, pub set_r12, general],
    [r13, pub set_r13, general],
    [r14, pub set_r14, general],
    [r15, pub set_r15, general],
    [rip, pub set_rip],
    [rflags, write_rflags]
);

pub use super::fpu::{FpuContext, X87_INITIAL_CONTROL_WORD, XStateFeatures};

pub(crate) fn init_fpu(args: &crate::abi::BootArgs) {
    super::fpu::init(
        args.fpu_area_size as usize,
        args.fpu_mask,
        args.mxcsr_mask,
        args.fxsave_leak != 0,
    );
}
