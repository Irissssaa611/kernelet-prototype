// SPDX-License-Identifier: MPL-2.0

//! Accesses an aligned word with one volatile integer load or store.

use ostd_pod::Pod;

use super::{word, Infallible, VmReader, VmWriter};
use crate::{Error, Result};

/// A marker trait for POD types that can be read or written with one instruction.
///
/// This trait is mostly a hint, since it's safe and can be implemented for _any_ POD type. If it
/// is implemented for a type that cannot be read or written with a single instruction, calling
/// `read_once`/`write_once` will lead to a failed compile-time assertion.
pub trait PodOnce: Pod {}

#[cfg(any(
    target_arch = "x86_64",
    target_arch = "riscv64",
    target_arch = "loongarch64",
    target_arch = "aarch64"
))]
mod pod_once_impls {
    use super::PodOnce;

    impl PodOnce for u8 {}
    impl PodOnce for u16 {}
    impl PodOnce for u32 {}
    impl PodOnce for u64 {}
    impl PodOnce for usize {}
    impl PodOnce for i8 {}
    impl PodOnce for i16 {}
    impl PodOnce for i32 {}
    impl PodOnce for i64 {}
    impl PodOnce for isize {}
}

impl VmReader<'_, Infallible> {
    /// Reads one naturally aligned 1-, 2-, 4-, or 8-byte word.
    ///
    /// Returns an error if the buffer is too short. Panics if the cursor is
    /// misaligned for the transfer width, even if `T` has a weaker alignment.
    pub fn read_once<T: PodOnce>(&mut self) -> Result<T> {
        const { assert!(matches!(size_of::<T>(), 1 | 2 | 4 | 8)) };
        if self.remain() < size_of::<T>() {
            return Err(Error::InvalidArgs);
        }
        let ptr = self.cursor();
        assert!(ptr.addr().is_multiple_of(size_of::<T>()));
        // SAFETY: The infallible reader covers this aligned integer load. The POD
        // representation accepts all bit patterns, including those of an aggregate.
        let val = unsafe {
            match size_of::<T>() {
                1 => T::from_bytes(&word::read_once(ptr).to_ne_bytes()),
                2 => T::from_bytes(&word::read_once(ptr.cast::<u16>()).to_ne_bytes()),
                4 => T::from_bytes(&word::read_once(ptr.cast::<u32>()).to_ne_bytes()),
                8 => T::from_bytes(&word::read_once(ptr.cast::<u64>()).to_ne_bytes()),
                _ => unreachable!(),
            }
        };
        self.skip(size_of::<T>());
        Ok(val)
    }
}

impl VmWriter<'_, Infallible> {
    /// Writes one naturally aligned 1-, 2-, 4-, or 8-byte word.
    ///
    /// Returns an error if the buffer is too short. Panics if the cursor is
    /// misaligned for the transfer width, even if `T` has a weaker alignment.
    pub fn write_once<T: PodOnce>(&mut self, value: &T) -> Result<()> {
        const { assert!(matches!(size_of::<T>(), 1 | 2 | 4 | 8)) };
        if self.avail() < size_of::<T>() {
            return Err(Error::InvalidArgs);
        }
        let ptr = self.cursor();
        assert!(ptr.addr().is_multiple_of(size_of::<T>()));
        let bytes = value.as_bytes();
        // SAFETY: The infallible writer covers this aligned integer store. Using a
        // scalar ensures an aggregate with a weaker alignment still transfers once.
        unsafe {
            match size_of::<T>() {
                1 => word::write_once(ptr, bytes[0]),
                2 => word::write_once(ptr.cast::<u16>(), u16::from_bytes(bytes)),
                4 => word::write_once(ptr.cast::<u32>(), u32::from_bytes(bytes)),
                8 => word::write_once(ptr.cast::<u64>(), u64::from_bytes(bytes)),
                _ => unreachable!(),
            }
        }
        self.skip(size_of::<T>());
        Ok(())
    }
}
