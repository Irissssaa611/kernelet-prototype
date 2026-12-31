/* SPDX-License-Identifier: GPL-2.0 */
/*
 * The coroutine switch.
 *
 * Kernelet code for a carrier runs on a vmalloc'ed kernelet stack,
 * not on the carrier's 16 KiB Linux stack. This saves the callee-saved
 * registers, swaps rsp, and restores the other stack's callee-saved registers:
 * Linux calls and returns on its own stack. The guest uses jumps in both
 * directions so no guest return prediction spans a trip through user mode.
 *
 * Both stacks belong to the same Linux task, and rsp is valid at every
 * instruction, so being preempted in the middle is harmless.
 *
 * objtool cannot follow this, hence OBJECT_FILES_NON_STANDARD_switch.o in the
 * Kbuild file.
 */

#include <linux/linkage.h>
#include <asm/ibt.h>
#include <asm/nospec-branch.h>
#include <asm/unwind_hints.h>

#include "offsets.h"

.macro SAVE_CALLEE
	pushq	%rbp
	pushq	%rbx
	pushq	%r12
	pushq	%r13
	pushq	%r14
	pushq	%r15
.endm

.macro RESTORE_CALLEE
	popq	%r15
	popq	%r14
	popq	%r13
	popq	%r12
	popq	%rbx
	popq	%rbp
.endm

// A dead coroutine leaves its stack for the last time.
// A non-null `flat_entry` means Linux parked only a return address.
// `klet_enter` clears the hook before parking a C frame.
SYM_CODE_START(klet_switch)
	UNWIND_HINT_FUNC
	ENDBR
	SAVE_CALLEE
	movq	%rsp, CARRIER_CORO_SP(%rdi)
	movq	%rsi, %rsp
	UNWIND_HINT_UNDEFINED
	cmpq	$0, CARRIER_FLAT_ENTRY(%rdi)
	jne	.Lflat_committed
.Lrestore_host:
	RESTORE_CALLEE
	UNWIND_HINT_FUNC
	RET
SYM_CODE_END(klet_switch)

// The Linux call remains on the Linux stack until this hook exits.
// The guest stack contains an explicit continuation, never a return address.
SYM_CODE_START(klet_resume_user)
	UNWIND_HINT_FUNC
	ENDBR
	SAVE_CALLEE
	movq	%rsp, (%rdi)
	movq	%rsi, %rsp
	UNWIND_HINT_UNDEFINED
	movq	%rdx, %rax
.Lresume_guest:
	RESTORE_CALLEE
	popq	%r11
	JMP_NOSPEC r11
SYM_CODE_END(klet_resume_user)

// Linux calls with only its return address below pt_regs. Its C entry
// has returned, so the guest can clobber every callee-saved register.
SYM_CODE_START(klet_flat_entry)
	UNWIND_HINT_FUNC
	ENDBR
	movq	%gs:klet_current_vrec(%rip), %rsi
	jmp	klet_flat_begin
SYM_CODE_END(klet_flat_entry)

// RAX is the carrier and RDI is the Linux syscall frame.
// The flat hook runs only without a randomized kernel stack offset.
SYM_CODE_START(klet_flat_resume)
	UNWIND_HINT_UNDEFINED
	leaq	-8(%rdi), %rdx
	movq	%rdx, CARRIER_LINUX_SP(%rax)
	movq	CARRIER_CORO_SP(%rax), %rsp
	movl	$RUN_SYSCALL, %eax
	jmp	.Lresume_guest
SYM_CODE_END(klet_flat_resume)

// vOSTD jumps here with RDI = context, RSI = continuation, RSP aligned to 16.
// Resolve the current carrier after guest execution, since the guest task
// may have blocked and resumed on another vCPU.
SYM_CODE_START(klet_user_run)
	UNWIND_HINT_UNDEFINED
	ENDBR
	movq	%gs:klet_current_vrec(%rip), %r10
	pushq	%rsi
	SAVE_CALLEE
	testq	%r10, %r10
	jz	.Lprepare
	movq	CARRIER_LINUX_SP-CARRIER_VREC(%r10), %r8
	cmpq	$0, CARRIER_FLAT_ENTRY-CARRIER_VREC(%r10)
	je	.Lprepare
	cmpq	$0, CARRIER_DEADLINE-CARRIER_VREC(%r10)
	jne	.Lprepare
	movq	%rdi, %rsi
	leaq	-CARRIER_VREC(%r10), %rdi
	movq	%rsp, %rdx
	movq	%r8, %rsp
.Lflat_return:
	UNWIND_HINT_FUNC
	leaq	8(%rsp), %rcx
	jmp	klet_flat_end

.Lprepare:
	UNWIND_HINT_UNDEFINED
	movq	%rsp, %rsi
	subq	$8, %rsp
	call	klet_prepare_user
	addq	$8, %rsp
	testq	%rax, %rax
	jz	.Lpending
	movq	CARRIER_LINUX_SP(%rax), %rsp
	cmpq	$0, CARRIER_FLAT_ENTRY(%rax)
	je	.Lrestore_host
	movq	%rax, %rdi
.Lflat_committed:
	UNWIND_HINT_FUNC
	xorl	%esi, %esi
	xorl	%edx, %edx
	jmp	.Lflat_return
.Lpending:
	UNWIND_HINT_UNDEFINED
	movl	$RUN_KERNEL_EVENT, %eax
	jmp	.Lresume_guest
SYM_CODE_END(klet_user_run)

/*
 * The first thing a fresh coroutine executes. klet_carrier_new() plants this
 * address where klet_resume_user will find it, and the carrier pointer where
 * the `popq %r12` will.
 */
SYM_CODE_START(klet_coro_trampoline)
	UNWIND_HINT_END_OF_STACK
	ENDBR
	movq	%r12, %rdi
	call	klet_coro_main
	/* klet_coro_main never returns. */
	int3
SYM_CODE_END(klet_coro_trampoline)

/*
 * void klet_run_on_linux_stack(void *linux_sp, struct klet_svc_args *args)
 *
 * Runs klet_svc_body(args) on the carrier's Linux stack and comes back. Every
 * service in the table but user_run (which leaves the kernelet stack by itself,
 * through klet_user_run) goes through here, stop included.
 *
 * `linux_sp` is where klet_resume_user parked the Linux stack, i.e. the
 * lowest byte of it that is in use; everything below is free. The call is
 * direct, so no retpoline thunk is needed.
 */
SYM_FUNC_START(klet_run_on_linux_stack)
	pushq	%rbp
	movq	%rsp, %rbp
	movq	%rdi, %rsp
	andq	$-16, %rsp
	movq	%rsi, %rdi
	call	klet_svc_body
	movq	%rbp, %rsp
	popq	%rbp
	RET
SYM_FUNC_END(klet_run_on_linux_stack)

/*
 * The eviction exit stub.
 *
 * The return hook or sweep redirects regs->ip here, so this is
 * entered by the interrupt's own `iret`, on the kernelet stack, at whatever rsp
 * the kernelet happened to have. Realign and make the ordinary switch back to
 * the carrier's Linux stack, never to return.
 */
SYM_CODE_START(klet_exit_stub)
	UNWIND_HINT_END_OF_STACK
	ENDBR
	cld	/* An asynchronous exit can interrupt a backward copy. */
	andq	$-16, %rsp
	call	klet_evict_leave
	/* klet_evict_leave never returns. */
	int3
SYM_CODE_END(klet_exit_stub)
