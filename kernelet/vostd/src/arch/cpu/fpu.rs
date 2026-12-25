// SPDX-License-Identifier: MPL-2.0

//! A tenant thread's floating-point and vector registers.

use alloc::boxed::Box;
use core::arch::x86_64::{_fxrstor64, _fxsave64, _xrstor64, _xsave64};

use bitflags::bitflags;
use spin::Once;

use super::context::FPU_FAULT;

// Standard XSAVE format with x87, SSE, AVX and the three AVX-512 components.
const USER_FEATURES: u64 = 0xe7;
const MAX_XSAVE_AREA_SIZE: usize = 4096;
const LEGACY_SIZE: usize = 512;
const MXCSR: usize = 24;
// The standard XSAVE header starts with XSTATE_BV. Its remaining bytes
// (XCOMP_BV and the reserved fields) must all be zero.
const HEADER_END: usize = LEGACY_SIZE + 64;

#[repr(align(64))]
#[derive(Clone, Debug)]
struct XSaveArea([u8; MAX_XSAVE_AREA_SIZE]);

// Also used on a failed restore. CpuSync will regard the live registers as
// the current thread's state while the kernel delivers the exception.
static INITIAL: XSaveArea = {
    let mut area = XSaveArea([0; MAX_XSAVE_AREA_SIZE]);
    area.0[0] = X87_INITIAL_CONTROL_WORD as u8;
    area.0[1] = (X87_INITIAL_CONTROL_WORD >> 8) as u8;
    area.0[MXCSR] = 0x80;
    area.0[MXCSR + 1] = 0x1f;
    area
};

struct Layout {
    size: usize,
    mask: u64,
    mxcsr_mask: u32,
    fxsave_leak: bool,
}

static LAYOUT: Once<Layout> = Once::new();

/// Records the layout supplied by the endovisor at boot.
pub(super) fn init(size: usize, mask: u64, mxcsr_mask: u32, fxsave_leak: bool) {
    assert!(size <= MAX_XSAVE_AREA_SIZE);
    assert_eq!(mask & !USER_FEATURES, 0);
    if mask == 0 {
        assert_eq!(size, LEGACY_SIZE);
    } else {
        assert!(size >= HEADER_END);
    }
    // Intel SDM Vol. 1, Sec. 11.6.6 specifies the fallback when MXCSR_MASK is zero.
    let mxcsr_mask = if mxcsr_mask == 0 { 0xffbf } else { mxcsr_mask };
    LAYOUT.call_once(|| Layout {
        size,
        mask,
        mxcsr_mask,
        fxsave_leak,
    });
}

/// Private floating-point and vector state of a tenant thread.
#[derive(Clone, Debug)]
pub struct FpuContext {
    area: Box<XSaveArea>,
    // Signal return and ptrace write through OSTD's mutable views.
    // Hardware saves and new contexts need no validation on restore.
    edited: bool,
}

impl FpuContext {
    /// Creates an initial context, with an empty abridged x87 tag word.
    pub fn new() -> Self {
        Self {
            area: Box::new(INITIAL.clone()),
            edited: false,
        }
    }

    /// Checks the control fields consumed by FXRSTOR or standard XRSTOR.
    pub fn is_valid(&self) -> bool {
        let layout = LAYOUT.get().unwrap();
        let mxcsr = u32::from_le_bytes(self.area.0[MXCSR..MXCSR + 4].try_into().unwrap());
        if mxcsr & !layout.mxcsr_mask != 0 {
            return false;
        }
        let Some(features) = self.features() else {
            return true;
        };
        features.bits() & !layout.mask == 0 && self.area.0[LEGACY_SIZE + 8..HEADER_END] == [0; 56]
    }

    /// Saves the live user registers to this context.
    pub fn save(&mut self) {
        let mask = LAYOUT.get().unwrap().mask;
        if self.edited {
            // XSAVE leaves unrequested bits and reserved header bytes untouched.
            self.area.0[LEGACY_SIZE..HEADER_END].fill(0);
            self.edited = false;
        }
        let ptr = self.area.0.as_mut_ptr();
        // SAFETY: The private, 64-byte aligned allocation covers every enabled
        // component. The platform keeps the current task's registers live.
        unsafe {
            if mask == 0 {
                _fxsave64(ptr);
            } else {
                _xsave64(ptr, mask);
            }
        }
    }

    /// Restores this context into the live user registers.
    pub fn load(&self) {
        let layout = LAYOUT.get().unwrap();
        let ptr = if self.edited && !self.is_valid() {
            // UserContext::run consumes the fault before the tenant executes.
            FPU_FAULT.store(true);
            INITIAL.0.as_ptr()
        } else {
            self.area.0.as_ptr()
        };
        // SAFETY: Both sources are aligned and hold a valid register image.
        // On affected AMD CPUs initialize the x87 pointers before restoring,
        // as in Linux's restore_fpregs_from_fpstate().
        unsafe {
            if layout.fxsave_leak {
                core::arch::asm!("fnclex", "emms", "fild dword ptr [{}]", in(reg) ptr, options(nostack));
            }
            if layout.mask == 0 {
                _fxrstor64(ptr);
            } else {
                _xrstor64(ptr, layout.mask);
            }
        }
    }

    /// Returns the signal image, excluding unused backing storage.
    pub fn as_bytes(&self) -> &[u8] {
        &self.area.0[..LAYOUT.get().unwrap().size]
    }

    /// Borrows the private image for signal return. Validate it at the next load.
    pub fn as_bytes_mut(&mut self) -> &mut [u8] {
        self.edited = true;
        &mut self.area.0[..LAYOUT.get().unwrap().size]
    }

    /// Returns the legacy x87/SSE state area.
    pub fn fxsave_area(&self) -> &[u8; LEGACY_SIZE] {
        self.area.0[..LEGACY_SIZE].try_into().unwrap()
    }

    /// Borrows the legacy area for a ptrace register update.
    pub fn fxsave_area_mut(&mut self) -> &mut [u8; LEGACY_SIZE] {
        self.edited = true;
        (&mut self.area.0[..LEGACY_SIZE]).try_into().unwrap()
    }

    /// Borrows the XSAVE presence flags for a ptrace register update.
    pub fn features_mut(&mut self) -> Option<&mut XStateFeatures> {
        if LAYOUT.get().unwrap().mask == 0 {
            return None;
        }
        self.edited = true;
        // SAFETY: Offset 512 is naturally aligned in the 64-byte aligned area.
        // All bit patterns are valid for the transparent flags and the borrow is exclusive.
        Some(unsafe { &mut *self.area.0.as_mut_ptr().add(LEGACY_SIZE).cast() })
    }

    /// Returns the XSAVE component flags, or None for FXSAVE.
    pub fn features(&self) -> Option<XStateFeatures> {
        (LAYOUT.get().unwrap().mask != 0).then(|| {
            let bytes = self.area.0[LEGACY_SIZE..LEGACY_SIZE + 8]
                .try_into()
                .unwrap();
            XStateFeatures::from_bits_retain(u64::from_le_bytes(bytes))
        })
    }
}

impl Default for FpuContext {
    fn default() -> Self {
        Self::new()
    }
}

/// XSAVE state-component flags (`XSTATE_BV`).
///
/// Reference: <https://elixir.bootlin.com/linux/v6.16.5/source/arch/x86/include/asm/fpu/types.h#L133-L134>.
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct XStateFeatures(u64);

bitflags! {
    impl XStateFeatures: u64 {
        /// x87 floating-point state.
        const X87 = 1 << 0;
        /// SSE state.
        const SSE = 1 << 1;

        // Preserve extended state-component bits when updating the legacy state.
        const _   = !0;
    }
}

/// The initial x87 FPU control word.
///
/// Refer to Intel SDM, Table 10-1:
/// "IA-32 and Intel® 64 Processor States Following Power-up, Reset, or INIT (Contd.)".
pub const X87_INITIAL_CONTROL_WORD: u16 = 0x037f;
