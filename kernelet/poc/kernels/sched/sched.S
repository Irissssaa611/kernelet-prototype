# SPDX-License-Identifier: MPL-2.0
#
# The sched kernel's tenant program.
#
# No stack is used, because the kernel proper maps none: every instruction here
# runs out of registers only. The kernel proper puts a role in %rdi before the
# first entry to user mode.
#
#   rdi = 0            spin in user mode without making any system calls
#   rdi = 2            the switch measurement: yield in a tight loop, timing
#                      each yield from user mode with rdtsc, and pass the last
#                      one's cycles to the kernel in rsi on the next yield
#   rdi = other seed   check XMM, TLS and PKRU across switches. Initially
#                      rsi selects nonzero selectors and a changed PKRU,
#                      and r10 says whether Linux enabled FSGSBASE.
#
# System calls the kernel proper understands (its own numbers, not Linux's):
#   3000  yield: give up the processor (rsi: the last yield's cycles, or 0)
#   3001  check in (rsi: completed checks, r9: OSPKE enabled)
#   3002  report a register failure in rsi, as decoded by handle_syscall

	.equ	REG_FAILURE_XMM, 0
	.equ	REG_FAILURE_SELECTOR, 1
	.equ	REG_FAILURE_PKRU, 2
	.equ	REG_FAILURE_FS_BASE, 3
	.equ	REG_FAILURE_GS_BASE, 4

	.global _start
	.section .text
_start:
	cmpq	$2, %rdi
	je	pingpong
	testq	%rdi, %rdi
	jnz	fpu_start

	# --- a plain CPU-bound tenant thread ---------------------------------
cpu_loop:
	pause
	jmp	cpu_loop

	# --- the switch measurement -------------------------------------------
	# The cycles from just before a yield to just after it, read in user mode
	# as the native measurement in runtime/run-sched.c reads them, so that the
	# two are counted from the same point. r12 survives the system call; rax,
	# rdx (rdtsc) and rcx, r11 (syscall) do not need to.
pingpong:
	xorl	%esi, %esi		# no sample yet
1:	rdtsc
	shlq	$32, %rdx
	orq	%rdx, %rax
	movq	%rax, %r12		# t0
	movq	$3000, %rax		# yield, rsi = the previous sample
	syscall
	rdtsc
	shlq	$32, %rdx
	orq	%rdx, %rax
	subq	%r12, %rax
	movq	%rax, %rsi		# this sample, for the next yield
	jmp	1b

	# --- the floating-point tenant thread --------------------------------
	# Four distinct values derived from the seed, one per xmm register. If
	# the kernel proper's FpuContext save/load did not work, another thread's
	# values would show up here.
	# r12..r15, not r8..r11: the `syscall` instruction itself puts the return
	# address in rcx and RFLAGS in r11, so r11 cannot hold anything across it.
fpu_start:
	# A new context must initialize XMM state even if its XSAVE header is empty.
	por	%xmm1, %xmm0
	por	%xmm2, %xmm0
	por	%xmm3, %xmm0
	pxor	%xmm4, %xmm4
	pcmpeqb	%xmm4, %xmm0
	pmovmskb %xmm0, %eax
	cmpl	$0xffff, %eax
	jne	fpu_bad

	# The null-selector thread keeps the initial PKRU so that its access
	# rights can match the carrier's. Toggle key 15 on the other thread.
	xorl	%r9d, %r9d
	movl	$7, %eax
	xorl	%ecx, %ecx
	cpuid
	testl	$0x10, %ecx		# CPUID.7.0:ECX.OSPKE
	jz	.Lselectors
	incl	%r9d
	xorl	%ecx, %ecx
	rdpkru
	testl	%esi, %esi		# nonzero for the full-snapshot thread
	jz	.Lkeep_pkru
	xorl	$(1 << 30), %eax	# access-disable bit for key 15
	xorl	%edx, %edx
	wrpkru
.Lkeep_pkru:
	movl	%eax, %r8d
.Lselectors:
	xorl	%ebx, %ebx
	testl	%esi, %esi
	jz	.Lset_tls
	movw	%ss, %bx
.Lset_tls:
	movw	%bx, %fs
	movw	%bx, %gs

	# The low seed word and its complement are distinct, canonical user
	# addresses. Install both after loading the selectors, which can reset them.
	testl	%r10d, %r10d		# Linux enabled FSGSBASE
	jz	.Lseed_xmm
	movl	%edi, %eax
	wrfsbase %rax
	notl	%eax
	wrgsbase %rax
.Lseed_xmm:
	movq	%rdi, %r12		# r12 = seed
	movabsq	$0x1111111111111111, %rax
	movq	%rdi, %r13
	xorq	%rax, %r13
	movabsq	$0x2222222222222222, %rax
	movq	%rdi, %r14
	xorq	%rax, %r14
	movabsq	$0x3333333333333333, %rax
	movq	%rdi, %r15
	xorq	%rax, %r15

	movq	%r12, %xmm0
	movq	%r13, %xmm1
	movq	%r14, %xmm2
	movq	%r15, %xmm3
	xorl	%esi, %esi

fpu_loop:
	movq	$3001, %rax		# check in: the kernel switches threads
	syscall

	testl	%r9d, %r9d
	jz	.Lfpu_check_segments
	xorl	%ecx, %ecx
	rdpkru
	cmpl	%r8d, %eax
	jne	pkru_bad
.Lfpu_check_segments:
	movw	%fs, %ax
	cmpw	%bx, %ax
	jne	tls_bad
	movw	%gs, %ax
	cmpw	%bx, %ax
	jne	tls_bad
	testl	%r10d, %r10d
	jz	.Lcheck_xmm
	movl	%r12d, %edx
	rdfsbase %rax
	cmpq	%rdx, %rax
	jne	fs_bad
	notl	%edx
	rdgsbase %rax
	cmpq	%rdx, %rax
	jne	gs_bad
.Lcheck_xmm:
	movq	%xmm0, %rax
	cmpq	%r12, %rax
	jne	fpu_bad
	movq	%xmm1, %rax
	cmpq	%r13, %rax
	jne	fpu_bad
	movq	%xmm2, %rax
	cmpq	%r14, %rax
	jne	fpu_bad
	movq	%xmm3, %rax
	cmpq	%r15, %rax
	jne	fpu_bad

	incq	%rsi
	movl	$20000, %ecx		# burn a little user time between checks
fpu_burn:
	decl	%ecx
	jnz	fpu_burn
	jmp	fpu_loop

pkru_bad:
	movl	%eax, %edx		# observed value, expected value in r8d
	movl	$REG_FAILURE_PKRU, %esi
	jmp	.Lreport_failure
fs_bad:
	movl	$REG_FAILURE_FS_BASE, %esi
	jmp	.Lreport_failure
gs_bad:
	movl	$REG_FAILURE_GS_BASE, %esi
	jmp	.Lreport_failure
tls_bad:
	movl	$REG_FAILURE_SELECTOR, %esi
	jmp	.Lreport_failure
fpu_bad:
	movl	$REG_FAILURE_XMM, %esi
.Lreport_failure:
	movl	$3002, %eax
	syscall
	jmp	.Lreport_failure
