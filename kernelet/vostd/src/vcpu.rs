// SPDX-License-Identifier: MPL-2.0

//! The virtual CPU record and virtual-interrupt upcall.
//!
//! A carrier carries a virtual CPU, not a task. Everything in this module is the
//! part of vOSTD that stands where hardware stands on bare metal: the local
//! interrupt-enable flag, the interrupt entry stub, the reschedule IPI and the
//! idle instruction.
//!
//! # Finding the record without a service call
//!
//! Linux publishes a pointer to the running carrier's embedded record on
//! each host CPU.
//! On migration, Linux publishes the same record in the new CPU's slot
//! before the carrier resumes.
//! IRQ callbacks return to this vCPU. A page fault handler may block.
//! Discard the pointer before a guest scheduling point.

use core::{
    arch::{asm, global_asm},
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{
    abi::{self, BootArgs, GrantKind, VcpuRec},
    arch::{cpu::context::GeneralRegs, trap},
    cpu::PrivilegeLevel,
};

static GS_VREC: AtomicUsize = AtomicUsize::new(0);
const RFLAGS_AC: usize = 1 << 18;
static IMAGE_TEXT_LO: AtomicUsize = AtomicUsize::new(0);
static IMAGE_TEXT_HI: AtomicUsize = AtomicUsize::new(0);

/// Records the GS displacement and text bounds.
/// Called once, from `kernelet_entry`.
pub(crate) fn init_host_offsets(boot: &BootArgs) {
    IMAGE_TEXT_LO.store(boot.image_text_lo as usize, Ordering::Relaxed);
    IMAGE_TEXT_HI.store(boot.image_text_hi as usize, Ordering::Relaxed);
    // Published last: it is what `is_up` tests.
    GS_VREC.store(boot.gs_vrec as usize, Ordering::Release);
}

/// Whether the record can be found yet.
#[inline]
pub(crate) fn is_up() -> bool {
    GS_VREC.load(Ordering::Acquire) != 0
}

/// This vCPU's record.
///
/// Only valid after the boot CPU has published the offset.
/// Never retain the result across a guest scheduling point.
#[inline(always)]
pub(crate) fn vrec() -> &'static VcpuRec {
    // SAFETY: the carrier owns a live record throughout guest execution.
    unsafe { &*vrec_ptr() }
}

/// Returns a raw pointer to the running carrier's vCPU record.
///
/// Use the original allocation pointer to address the trailing cells.
/// A reference to the record covers only the fixed-size prefix.
#[inline]
pub(crate) fn vrec_ptr() -> *mut VcpuRec {
    // SAFETY: the boot CPU publishes the displacement before guest cell access.
    unsafe { vrec_at(GS_VREC.load(Ordering::Relaxed)) }
}

/// Returns the current record once the boot CPU has published the GS offset.
///
/// As with `vrec`, discard the result before a guest scheduling point.
#[inline]
pub(crate) fn try_vrec() -> Option<&'static VcpuRec> {
    // One acquire load both checks publication and supplies the displacement.
    let offset = GS_VREC.load(Ordering::Acquire);
    if offset == 0 {
        return None;
    }
    // SAFETY: the published displacement selects the running carrier's record.
    Some(unsafe { &*vrec_at(offset) })
}

/// Loads the running carrier's record from the host per-CPU area.
///
/// # Safety
///
/// `offset` must be the GS displacement published by the endovisor.
#[inline]
unsafe fn vrec_at(offset: usize) -> *mut VcpuRec {
    let rec: *mut VcpuRec;
    // SAFETY: the endovisor installs the pointer before guest entry and on
    // every switch-in. The carrier keeps this allocation alive while running.
    unsafe {
        asm!("mov {rec}, gs:[{offset}]", rec = out(reg) rec, offset = in(reg) offset,
             options(nostack, readonly, preserves_flags));
    }
    rec
}

/// Tells the endovisor the low bound of the kernelet stack the current OSTD task
/// is on, so that it will not push an upcall frame onto a stack with no room.
#[inline(always)]
pub(crate) fn publish_stack_limit(base: usize) {
    let Some(rec) = try_vrec() else {
        return;
    };
    // SAFETY: the field belongs to this vCPU's record and only vOSTD writes it.
    unsafe { core::ptr::write_volatile(rec.stack_limit.get(), base as u64) }
}

/// This vCPU's index.
#[inline(always)]
pub(crate) fn current_id() -> u32 {
    try_vrec().map_or(0, |rec| rec.vcpu_id)
}

// ---------------------------------------------------------------------------
// Virtual interrupts
// ---------------------------------------------------------------------------

/// Whether any virtual interrupt is waiting for this vCPU.
#[inline(always)]
pub(crate) fn has_pending() -> bool {
    try_vrec().is_some_and(|rec| rec.pending.load(Ordering::Relaxed) != 0)
}

// The assembly upcall stub. Never called: the endovisor points an interrupted
// instruction pointer at it.
//
// It is entered by the host interrupt's own `iret`, on the current OSTD task's
// kernelet stack, at an arbitrary instruction boundary, so it must put every
// general register and RFLAGS back. The interrupted instruction pointer is a
// slot reserved *before* the flags are pushed, so that the last two
// instructions can be `popfq; ret` and touch nothing the interrupted code can
// see. The slot is reserved with `lea`, not `sub`: `sub` writes the arithmetic
// flags, and the `pushfq` after it would then save the flags of the `sub`
// rather than the interrupted code's. An upcall that lands between a compare
// and the instruction that consumes its result (a `setne` or a `jz`) would
// silently change what that code decided. Kernel code has no red zone, so
// pushing below the interrupted `rsp` is safe, and its alignment is unknown,
// so `rsp` is realigned for the call out of `rbp` (already saved).
//
// Stack, with S the `rsp` the interrupt returned with:
//
// ```text
//   S-8                 the interrupted instruction pointer
//   S-16                RFLAGS
//   S-24 .. S-136       GeneralRegs in the same order as pt_regs
// ```
global_asm!(
    // A dedicated section lets the PIE linker retain this entry stub with
    // the code that references it. The loader takes executable bounds from
    // the final `PT_LOAD` segment, which includes this section.
    ".pushsection .text.klet_virq_entry, \"ax\", @progbits",
    ".code64",
    "",
    ".global klet_virq_entry",
    ".type klet_virq_entry, @function",
    "klet_virq_entry:",
    "  lea rsp, [rsp - 8]",
    "  pushfq",
    // The interrupted instruction may be a backward string copy. Rust requires DF clear.
    "  cld",
    "  push rdi",
    "  push rsi",
    "  push rdx",
    "  push rcx",
    "  push rax",
    "  push r8",
    "  push r9",
    "  push r10",
    "  push r11",
    "  push rbx",
    "  push rbp",
    "  push r12",
    "  push r13",
    "  push r14",
    "  push r15",
    "  mov rbp, rsp",
    "  mov rdi, rsp",
    "  and rsp, -16",
    "  call klet_virq_body",
    "  mov rsp, rbp",
    "  mov [rsp + 128], rax",
    "  pop r15",
    "  pop r14",
    "  pop r13",
    "  pop r12",
    "  pop rbp",
    "  pop rbx",
    "  pop r11",
    "  pop r10",
    "  pop r9",
    "  pop r8",
    "  pop rax",
    "  pop rcx",
    "  pop rdx",
    "  pop rsi",
    "  pop rdi",
    "  popfq",
    "  ret",
    ".size klet_virq_entry, .-klet_virq_entry",
    ".popsection",
);

unsafe extern "C" {
    /// The address the endovisor redirects to. Never called as a function.
    pub(crate) fn klet_virq_entry();
}

#[repr(C)]
struct UpcallFrame {
    general: GeneralRegs,
    flags: usize,
}

const _: () = assert!(size_of::<UpcallFrame>() == 128);

/// Take a synchronous exception before considering asynchronous IRQs.
#[unsafe(no_mangle)]
extern "C" fn klet_virq_body(saved: &mut UpcallFrame) -> u64 {
    let rec = vrec();
    // SAFETY: Linux masks upcalls before entry. Snapshot the carrier's
    // registers on this task before a handler can schedule or fault again.
    let info = unsafe { rec.upcall.read_volatile() };
    let ip = info.ip;

    // The endovisor gave us this address; check it before ever returning to it.
    let lo = IMAGE_TEXT_LO.load(Ordering::Relaxed);
    let hi = IMAGE_TEXT_HI.load(Ordering::Relaxed);
    if lo != 0 && (ip < lo || ip >= hi) {
        panic!("the host tried to resume kernelet code at {:#x}", ip);
    }

    let resume = if info.vector != 0 {
        // SAFETY: This vCPU owns the slot until the original mask is restored.
        unsafe {
            (&raw mut (*rec.upcall).vector).write_volatile(0);
            rec.irq_off.get().write_volatile(info.irq_off);
        }
        trap::handle_kernel_page_fault(saved.general, info)
    } else {
        dispatch_irqs(rec, PrivilegeLevel::Kernel);
        crate::task::preempt::cpu_local::unmask_without_delivery();
        ip
    };
    if resume == ip {
        saved.flags |= info.flags & RFLAGS_AC;
    }
    resume as u64
}

/// Returns only the grant for the region that just ended.
/// A switch between the load and the service can invalidate the token.
#[inline(always)]
pub(crate) fn return_slice(rec: &VcpuRec, kind: GrantKind) {
    let grant = rec.grant.load(Ordering::Acquire);
    if kind.matches(grant) {
        // SAFETY: The service checks the token against this carrier's live grant.
        unsafe { (abi::svc().slice_yield)(grant) }
    }
}

#[inline]
fn end_dispatch(rec: &VcpuRec) {
    rec.dispatch.store(0, Ordering::Release);
    return_slice(rec, GrantKind::Dispatch);
}

/// Runs both synchronous and asynchronous callbacks on this vCPU's stack.
/// Only the L1 bottom half may unmask IRQs. A nested entry grows the
/// active stack downward and returns masked before restoring RSP.
fn dispatch_irqs(rec: &VcpuRec, interrupted: PrivilegeLevel) {
    debug_assert!(crate::task::preempt::cpu_local::irq_is_off());
    // SAFETY: Callers hold the local IRQ mask and pass the current
    // carrier's record. No handler may switch guest tasks or unwind out.
    unsafe { call_on_irq_stack(rec, interrupted) }
}

/// # Safety
///
/// The local vCPU must own `rec` and mask interrupts across both stack switches.
/// Its bootstrap stack must be either current or permanently abandoned.
#[unsafe(naked)]
unsafe extern "C" fn call_on_irq_stack(rec: &VcpuRec, interrupted: PrivilegeLevel) {
    core::arch::naked_asm!(
        // SysV passes the arguments in RDI and RSI. Keep them for the callee.
        // During bootstrap or a nested drain, continue below the live frames.
        "mov rdx, [rdi + {top}]",
        "mov rax, rdx",
        "sub rax, rsp",
        "cmp rax, [rdi + {size}]",
        "jbe 2f",
        // The first task switch discards the bootstrap context. Its page-
        // aligned stack top now satisfies the SysV alignment for a call.
        "push rbp",
        "mov rbp, rsp",
        "mov rsp, rdx",
        "call {handlers}",
        "mov rsp, rbp",
        "pop rbp",
        "ret",
        "2:",
        "jmp {handlers}",
        top = const core::mem::offset_of!(VcpuRec, irq_stack_top),
        size = const core::mem::offset_of!(VcpuRec, irq_stack_size),
        handlers = sym run_handlers,
    );
}

/// Takes every pending virtual interrupt of `rec` and runs what it means.
extern "C" fn run_handlers(rec: &VcpuRec, interrupted: PrivilegeLevel) {
    // Linux marks dispatch active even for a nested redirect. Only the
    // outer batch owns that flag and its host time slice.
    let nested = crate::irq::InterruptLevel::current().is_interrupt_context();
    loop {
        let pending = rec.pending.swap(0, Ordering::AcqRel);
        if pending == 0 {
            // An upcall starts at redirection, even if there is no work left.
            if !nested && rec.dispatch.load(Ordering::Relaxed) != 0 {
                end_dispatch(rec);
            }
            break;
        }
        // Synchronous delivery and subsequent batches start here.
        if !nested {
            rec.dispatch.store(1, Ordering::Release);
        }
        if pending & abi::VIRQ_TICK != 0 {
            let user = rec.user_ticks.swap(0, Ordering::AcqRel);
            let kernel = rec.kernel_ticks.swap(0, Ordering::AcqRel);
            let deliver_fn = |samples, privilege| {
                crate::irq::enter(
                    || {
                        crate::timer::call_timer_callback_functions(samples);
                        crate::irq::run_bottom_half(crate::irq::TIMER_VECTOR);
                        crate::typed_io::run_cleanup();
                    },
                    privilege,
                );
            };
            if user != 0 {
                deliver_fn(user, PrivilegeLevel::User);
            }
            if kernel != 0 {
                deliver_fn(kernel, PrivilegeLevel::Kernel);
            }
            if user == 0 && kernel == 0 {
                // An idle wake services timer deadlines without charging CPU time.
                deliver_fn(0, interrupted);
            }
        }
        if pending & abi::VIRQ_BALLOON != 0 {
            crate::irq::enter(crate::mm::frame::allocator::inflate, interrupted);
        }
        if pending & abi::VIRQ_CONSOLE != 0 {
            crate::irq::enter(crate::console::notify_input, interrupted);
        }
        if pending & abi::VIRQ_LINES != 0 {
            crate::irq::enter(
                || {
                    crate::irq::dispatch_lines();
                    // A line callback may raise a softirq, as a completed
                    // block request does. Run the bottom half now, as OSTD
                    // does after every hardware interrupt, so that the work
                    // does not wait for the next tick.
                    crate::irq::run_bottom_half(crate::irq::DEVICE_LINE_VECTOR);
                },
                interrupted,
            );
        }
        if pending & abi::VIRQ_KICK != 0 {
            // What a reschedule IPI means: look again at who should run.
            // A device line is not such a request. A line callback that wakes
            // a task goes through the scheduler, which asks for preemption
            // itself when the woken task should run. Asking here as well
            // would make a vCPU whose only runnable task was interrupted
            // yield to its idle task and sleep until the next tick.
            crate::task::preempt::cpu_local::set_need_preempt();
        }
        if !nested {
            end_dispatch(rec);
        }
    }
}

/// Drains an event reported by `user_run` before checking for signals.
/// Transfer the user-entry guard so L1 can unmask during callbacks.
#[cold]
pub(crate) fn deliver_user_event(guard: crate::irq::DisabledLocalIrqGuard, level: PrivilegeLevel) {
    use crate::task::preempt::cpu_local;

    cpu_local::mask_for_dispatch(guard);
    dispatch_irqs(vrec(), level);
    cpu_local::unmask_without_delivery();
}

/// Returns the distance from the IRQ stack top, or a value larger than
/// the stack size when running on a task stack.
#[inline]
pub(crate) fn irq_stack_used(rec: &VcpuRec) -> usize {
    let sp: usize;
    // SAFETY: Only reads the current stack pointer.
    unsafe {
        asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags));
    }
    rec.irq_stack_top.wrapping_sub(sp)
}

/// Drains pending interrupts without changing the caller's IRQ mask or switching tasks.
pub(crate) fn deliver_no_switch() {
    if !is_up() {
        return;
    }
    crate::task::preempt::cpu_local::with_irqs_masked(|| {
        let rec = vrec();
        // Linux checks headroom on redirects. Synchronous delivery on
        // guard release must also leave half the 64 KiB IRQ stack for
        // nested handlers and Linux entry. The outer loop will retry.
        if crate::irq::InterruptLevel::current().is_interrupt_context()
            && irq_stack_used(rec) > rec.irq_stack_size / 2
        {
            return;
        }
        dispatch_irqs(rec, PrivilegeLevel::Kernel);
    });
}

/// Delivers pending virtual interrupts in guest kernel context.
#[inline]
pub(crate) fn deliver_pending_no_switch() {
    if has_pending() {
        deliver_no_switch();
    }
}

// ---------------------------------------------------------------------------
// Services
// ---------------------------------------------------------------------------

/// Makes virtual CPU `id` take a KICK as soon as it can. What a reschedule IPI
/// is on bare metal.
pub(crate) fn kick(id: u32) {
    // SAFETY: the service only touches the named vCPU's record and carrier.
    unsafe { (abi::svc().vcpu_kick)(id as u64) }
}

/// Starts virtual CPU `id`.
pub fn boot(id: u32) {
    // SAFETY: as above.
    unsafe { (abi::svc().vcpu_boot)(id as u64) }
}

/// Sleeps only if the vCPU still has no scheduling request.
pub(crate) fn idle(deadline_ns: u64) {
    use crate::task::preempt::cpu_local;

    if !is_up() || cpu_local::need_preempt() {
        return;
    }
    // vcpu_idle counts as a sleeping service, and is a drain point for
    // dropped address spaces when the caller holds no guard.
    crate::sync::r2::assert_no_spin_lock("vcpu_idle");
    crate::sync::r2::assert_irqs_enabled("vcpu_idle");
    crate::mm::vm_space::retire::drain_if_safe();

    // An IRQ can consume a KICK and set need_preempt even during the
    // retire drain. Mask delivery from the final check through host entry.
    // Later kicks stay pending, so the host sees them or wakes the carrier.
    cpu_local::with_irqs_masked(|| {
        if cpu_local::need_preempt() {
            return;
        }
        #[cfg(feature = "track-idle-calls")]
        crate::klet::IDLE_CALLS.store(crate::klet::idle_calls() + 1);
        // SAFETY: the host checks pending events independently of the mask.
        unsafe { (abi::svc().vcpu_idle)(deadline_ns) }
    });
    // An idle return raises a timer interrupt, including when a pending kick
    // prevented sleep. Service it before the idle task tests for preemption.
    deliver_pending_no_switch();
}

/// Tells the host that this vCPU has been spinning on a lock whose holder may
/// be a vCPU the host has descheduled.
pub(crate) fn on_spin() {
    if !is_up() {
        return;
    }
    // SAFETY: as above.
    unsafe { (abi::svc().vcpu_on_spin)() }
}
