# FPU state management

`ostd::arch::cpu::context::FpuContext` holds one tenant thread's saved x86-64 floating-point and vector registers. A thread can change its registers while it runs. Call `save()` before reading the image if the live registers hold the latest values. Cloning the context copies only the saved image.

<div class="background">

**x86: floating-point state.** The floating-point unit (FPU) includes the x87 registers and the vector registers used by SSE, AVX and AVX-512 instructions. The MXCSR register controls rounding and exceptions for SSE and AVX. A legacy image holds x87 and SSE state. An extended image adds a header and space for additional register groups. Its presence bits tell the processor which groups to restore from the image. A clear bit requests the group's initial state.

</div>

## Saving and restoring a thread

| Operation | Effect |
|---|---|
| `FpuContext::new() -> Self` | Allocates an independent initial image with empty x87 registers, control word `X87_INITIAL_CONTROL_WORD` (`0x037f`) and MXCSR `0x1f80`. `Default::default()` does the same. |
| `clone(&self) -> Self` | Allocates an independent copy, preserving whether the image needs validation. |
| `save(&mut self)` | Replaces the saved state with the current vCPU's live user registers. A hardware save clears the need for validation. |
| `load(&self)` | Restores the image on the current vCPU. An invalid image produces a [user exception](#invalid-state) before the thread runs. |

Use these operations after vOSTD has initialized the FPU layout and heap. Saving and loading are synchronous. Neither operation sleeps or allocates a second image.

The caller tracks which thread owns the live registers. Exclude guest task switches while saving the old owner's state or changing ownership. If A's latest state is live, save it before loading B. If A resumes with its registers intact, both transfers can be skipped.

Load the incoming thread's state in `UserModeHooks::pre_user_run`. Keep virtual interrupts disabled through entry into that same thread on that vCPU. This requirement also applies when a load reports an error, because the next user entry consumes the pending exception.

## Reading and editing an image

Each view borrows storage owned by the context. End a mutable borrow before saving or loading the context. Use `as_bytes().len()` for the image size on this boot.

| Read | Edit | Contents |
|---|---|---|
| `as_bytes(&self) -> &[u8]` | `as_bytes_mut(&mut self) -> &mut [u8]` | The entire active image, as used by signal delivery and return. |
| `fxsave_area(&self) -> &[u8; 512]` | `fxsave_area_mut(&mut self) -> &mut [u8; 512]` | The legacy register area at the start of either format. |
| `features(&self) -> Option<XStateFeatures>` | `features_mut(&mut self) -> Option<&mut XStateFeatures>` | The extended image's presence bits (`XSTATE_BV`). Both methods return `None` for legacy images. |

For example, a debugger replacing the legacy registers must also set `XStateFeatures::X87 | XStateFeatures::SSE` when `features_mut()` returns `Some`. Preserve the other presence bits and the extended register data. Otherwise the processor can initialize a register group and discard the debugger's edit.

Obtaining a mutable view marks the image for validation, even if the caller writes nothing. Each subsequent `load()` checks the image until a hardware save replaces it. Calling `is_valid(&self) -> bool` checks the current bytes without changing the image, the validation requirement or the live registers.

## Formats and validation

The host selects one format for the sandbox. The legacy format uses 512 bytes. The standard XSAVE format uses 576 to 4096 bytes, depending on the enabled components. Both formats place MXCSR at byte offset 24.

`is_valid()` returns true exactly when the following conditions hold for the selected format.

- MXCSR uses only bits allowed by the host's MXCSR mask. A zero mask selects the architectural fallback `0x0000ffbf`.
- For XSAVE, the 64-bit `XSTATE_BV` at offset 512 selects only components enabled for this sandbox. The supported set comprises x87, SSE, AVX and the three AVX-512 components, limited by the host.
- For XSAVE, bytes 520 through 575 are zero. These bytes include the compaction field and the reserved header fields.

Compacted images, AMX tile state and supervisor components are unsupported. A saved image is specific to its layout. When copying in a signal frame, use the entire slice returned by `as_bytes_mut()` and the format of the receiving context.

## Invalid state

`load()` returns `()`. If validation fails, it loads the initial register values and leaves the edited image unchanged. The next user entry reports `ReturnReason::UserException` before any user instruction executes. The kernel can retrieve `CpuException::GeneralProtectionFault(None)` with `UserContext::take_exception()`. Asterinas translates that exception to `SIGSEGV`.

For example, setting bit 31 of MXCSR in a signal frame causes `SIGSEGV` when the thread tries to resume. Asterinas checks the same bit during a legacy `ptrace` register write and returns `EINVAL` before modifying the saved image.

An actual processor fault in a guest kernel restore instruction ends the sandbox. See [Carrier hooks](../design/carrier-hooks.md#the-patch-hunk-by-hunk) for host fault handling and [One carrier, many threads](../design/tasks-and-virtual-cpus.md#one-carrier-many-threads) for how Linux preserves the live registers.
