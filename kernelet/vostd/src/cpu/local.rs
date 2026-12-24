// SPDX-License-Identifier: MPL-2.0

//! CPU-local storage for virtual CPUs.
//!
//! Each carrier holds a relocated copy of the static cell template.
//! Dynamic cells and objects supporting remote access retain indexed slots.

use core::{any::TypeId, cell::UnsafeCell};

use super::{CpuId, MAX_CPUS};
use crate::util::id_set::Id;

/// One independently initialized value per virtual CPU.
/// A local IRQ guard permits borrowing the current slot. When `T: Sync`,
/// callers can also borrow another CPU's slot with [`Self::get_on_cpu`].
pub struct CpuLocal<T> {
    slots: UnsafeCell<[T; MAX_CPUS]>,
}

// SAFETY: A local borrow pins the caller to the owning vCPU. Other vCPUs
// may borrow the slot only when T is Sync.
unsafe impl<T: Send> Sync for CpuLocal<T> {}

impl<T> CpuLocal<T> {
    /// Creates the variable from an array of per-vCPU initial values.
    pub const fn new(slots: [T; MAX_CPUS]) -> Self {
        Self {
            slots: UnsafeCell::new(slots),
        }
    }

    /// Returns this virtual CPU's copy.
    pub fn get_with<'a>(&'a self, guard: &'a crate::irq::DisabledLocalIrqGuard) -> &'a T {
        let index = super::PinCurrentCpu::current_cpu(guard).as_usize();
        // SAFETY: The guard pins the caller to this slot's vCPU. Concurrent
        // remote borrows require T: Sync and are also shared references.
        unsafe { &(*self.slots.get())[index] }
    }
}

/// A statically allocated per-vCPU variable.
pub type StaticCpuLocal<T> = CpuLocal<T>;

impl<T: Sync> CpuLocal<T> {
    /// Borrows a slot that can safely be shared across CPUs.
    pub fn get_on_cpu(&self, cpu: CpuId) -> &T {
        // SAFETY: the CPU ID is in bounds and T permits shared access.
        unsafe { &(*self.slots.get())[cpu.as_usize()] }
    }
}

/// One copyable value per virtual CPU.
pub struct CpuLocalCell<T: Copy> {
    slots: UnsafeCell<[T; MAX_CPUS]>,
}

// SAFETY: as for `CpuLocal`.
unsafe impl<T: Copy + Send> Sync for CpuLocalCell<T> {}

impl<T: Copy> CpuLocalCell<T> {
    /// Creates the variable with `init` on every virtual CPU.
    pub const fn new(init: T) -> Self {
        Self {
            slots: UnsafeCell::new([init; MAX_CPUS]),
        }
    }

    #[inline(always)]
    fn with_slot<R>(&self, f: impl FnOnce(*mut T) -> R) -> R {
        // A generic copy can span several instructions. Exclude local IRQ
        // handlers as well as guest migration until the copy is complete.
        crate::task::preempt::cpu_local::with_irqs_masked(|| {
            let index = CpuId::current_racy().as_usize();
            // SAFETY: This vCPU owns the slot and cannot be reentered.
            f(unsafe { (self.slots.get() as *mut T).add(index) })
        })
    }

    /// Reads this virtual CPU's copy.
    pub fn load(&self) -> T {
        // SAFETY: only the pinned caller can access this slot.
        self.with_slot(|slot| unsafe { slot.read() })
    }

    /// Writes this virtual CPU's copy.
    pub fn store(&self, value: T) {
        // SAFETY: only the pinned caller can access this slot.
        self.with_slot(|slot| unsafe { slot.write(value) });
    }

    /// Reads the current slot under a guard already held by the caller.
    pub(crate) fn load_with(&self, guard: &crate::irq::DisabledLocalIrqGuard) -> T {
        let cpu = super::PinCurrentCpu::current_cpu(guard).as_usize();
        // SAFETY: the guard pins the caller and excludes local interrupt handlers.
        unsafe { (*self.slots.get())[cpu] }
    }

    /// Writes the current slot under a guard already held by the caller.
    pub(crate) fn store_with(&self, guard: &crate::irq::DisabledLocalIrqGuard, value: T) {
        let cpu = super::PinCurrentCpu::current_cpu(guard).as_usize();
        // SAFETY: the guard pins the caller and excludes local interrupt handlers.
        unsafe { (*self.slots.get())[cpu] = value };
    }

    fn update(&self, f: impl FnOnce(T) -> T) {
        let guard = crate::irq::disable_local();
        self.store_with(&guard, f(self.load_with(&guard)));
    }

    /// Adds to the current vCPU's value.
    pub fn add_assign(&self, rhs: T)
    where
        T: core::ops::Add<Output = T>,
    {
        self.update(|value| value + rhs);
    }

    /// Subtracts from the current vCPU's value.
    pub fn sub_assign(&self, rhs: T)
    where
        T: core::ops::Sub<Output = T>,
    {
        self.update(|value| value - rhs);
    }

    /// Sets bits in the current vCPU's value.
    pub fn bitor_assign(&self, rhs: T)
    where
        T: core::ops::BitOr<Output = T>,
    {
        self.update(|value| value | rhs);
    }
}

// Size alone cannot distinguish an integer from a multi-field copy.
// Each comparison folds away when the compiler instantiates the cell.
fn is_native_integer<T: 'static>() -> bool {
    let id = TypeId::of::<T>();
    id == TypeId::of::<u8>()
        || id == TypeId::of::<u16>()
        || id == TypeId::of::<u32>()
        || id == TypeId::of::<u64>()
        || id == TypeId::of::<usize>()
        || id == TypeId::of::<i8>()
        || id == TypeId::of::<i16>()
        || id == TypeId::of::<i32>()
        || id == TypeId::of::<i64>()
        || id == TypeId::of::<isize>()
}

unsafe extern "C" {
    pub(crate) static __cpu_local_start: u8;
    pub(crate) static __cpu_local_end: u8;
}

/// A template for one copyable value in every vCPU's local region.
/// Construct this object only through [`crate::cpu_local_cell!`].
#[repr(transparent)]
pub struct StaticCpuLocalCell<T: Copy + 'static>(UnsafeCell<T>);

// SAFETY: only the local vCPU accesses a copy, using a single instruction or
// masked interrupts. Values can pass between tasks, so they must be `Send`.
unsafe impl<T: Copy + Send> Sync for StaticCpuLocalCell<T> {}

impl<T: Copy> StaticCpuLocalCell<T> {
    /// Creates a template in the linker CPU-local section.
    ///
    /// # Safety
    ///
    /// The resulting object must be a static in `.cpu_local`.
    /// The image loader accepts at most one page of alignment for the template.
    #[doc(hidden)]
    pub const unsafe fn __new(value: T) -> Self {
        const { assert!(align_of::<T>() <= crate::mm::PAGE_SIZE) };
        Self(UnsafeCell::new(value))
    }

    /// Reads the local copy.
    /// A kernel upcall always returns to this vCPU.
    #[inline]
    pub fn load(&'static self) -> T {
        let ptr = self.as_ptr();
        if is_native_integer::<T>() {
            // SAFETY: an aligned integer of native width is read with one
            // x86 instruction. No guest scheduling point precedes the read.
            unsafe { ptr.read_volatile() }
        } else {
            crate::task::preempt::cpu_local::with_irqs_masked(|| {
                // SAFETY: the initialized copy cannot be modified by an upcall.
                unsafe { ptr.read() }
            })
        }
    }

    /// Writes the local copy, excluding upcalls for a generic copy.
    #[inline]
    pub fn store(&'static self, value: T) {
        let ptr = self.as_ptr();
        if is_native_integer::<T>() {
            // SAFETY: same single-instruction access guarantee as in load.
            unsafe { ptr.write_volatile(value) }
        } else {
            crate::task::preempt::cpu_local::with_irqs_masked(|| {
                // SAFETY: no local upcall can observe a partial copy.
                unsafe { ptr.write(value) }
            })
        }
    }

    /// Adds to the current vCPU's value.
    pub fn add_assign(&'static self, rhs: T)
    where
        T: core::ops::Add<Output = T>,
    {
        self.update(|value| value + rhs);
    }

    /// Subtracts from the current vCPU's value.
    pub fn sub_assign(&'static self, rhs: T)
    where
        T: core::ops::Sub<Output = T>,
    {
        self.update(|value| value - rhs);
    }

    /// Sets bits in the current vCPU's value.
    pub fn bitor_assign(&'static self, rhs: T)
    where
        T: core::ops::BitOr<Output = T>,
    {
        self.update(|value| value | rhs);
    }

    pub(crate) fn load_with(&'static self, _guard: &crate::irq::DisabledLocalIrqGuard) -> T {
        // SAFETY: the guard excludes local interrupts and guest migration.
        unsafe { self.as_ptr().read() }
    }

    pub(crate) fn store_with(&'static self, _guard: &crate::irq::DisabledLocalIrqGuard, value: T) {
        // SAFETY: the guard excludes local interrupts and guest migration.
        unsafe { self.as_ptr().write(value) }
    }

    fn update(&'static self, update_fn: impl FnOnce(T) -> T) {
        let guard = crate::irq::disable_local();
        self.store_with(&guard, update_fn(self.load_with(&guard)));
    }

    #[inline]
    fn as_ptr(&'static self) -> *mut T {
        crate::vcpu::vrec_ptr()
            .cast::<u8>()
            .wrapping_add(self.offset())
            .cast()
    }

    #[inline]
    fn offset(&'static self) -> usize {
        let offset = self as *const _ as usize - core::ptr::addr_of!(__cpu_local_start) as usize;
        debug_assert!(
            offset + size_of::<T>()
                <= core::ptr::addr_of!(__cpu_local_end) as usize
                    - core::ptr::addr_of!(__cpu_local_start) as usize
        );
        size_of::<crate::abi::VcpuRec>() + offset
    }
}

/// Declares CPU-local variables reached through a pinning guard.
///
/// Each vCPU gets an independent evaluation of the initializer.
#[macro_export]
macro_rules! cpu_local {
    ($( $(#[$attr:meta])* $vis:vis static $name:ident : $t:ty = $init:expr; )*) => {
        $(
            $(#[$attr])*
            $vis static $name: $crate::cpu::local::CpuLocal<$t> =
                $crate::cpu::local::CpuLocal::new(
                    [const { $init }; $crate::cpu::MAX_CPUS]
                );
        )*
    };
}

/// Declares one copy of each value per vCPU in the carrier's static template.
///
/// The macro generates a [`StaticCpuLocalCell`] for each declaration.
/// A helper that takes the address of a declared `u32` cell accepts
/// `&'static StaticCpuLocalCell<u32>`. Use [`CpuLocalCell::new`] for an
/// independently constructed cell with indexed storage.
///
/// Each value must be `Copy` and require at most 4096-byte alignment.
/// The image loader accepts at most 1 MiB for the entire template,
/// including padding between cells.
#[macro_export]
macro_rules! cpu_local_cell {
    ($( $(#[$attr:meta])* $vis:vis static $name:ident : $t:ty = $init:expr; )*) => {
        $(
            $(#[$attr])*
            #[unsafe(link_section = ".cpu_local")]
            $vis static $name: $crate::cpu::local::StaticCpuLocalCell<$t> = {
                let initial = $init;
                // SAFETY: this static is part of the loader's cell template.
                unsafe { $crate::cpu::local::StaticCpuLocalCell::__new(initial) }
            };
        )*
    };
}
