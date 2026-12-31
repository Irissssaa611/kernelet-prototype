// SPDX-License-Identifier: MPL-2.0

//! Linux locks whose guards cannot cross threads.

use core::{
    cell::UnsafeCell,
    ffi::c_void,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    ptr::NonNull,
};

use super::sys;
use crate::abi::ENOMEM;

// Mirrored by the class-key table in endovisor/typedio.c.
#[repr(u32)]
pub(super) enum LockClass {
    Backend,
    Setup,
    Pop,
    Queue,
    Instance,
    Endpoint,
    Pipe,
    Route,
}

pub struct Lock<T, const SLEEPING: bool> {
    raw: NonNull<c_void>,
    value: UnsafeCell<T>,
}

pub type SpinLock<T> = Lock<T, false>;
pub type Mutex<T> = Lock<T, true>;
// SAFETY: Linux locks serialize access; moving the owner requires T: Send.
unsafe impl<T: Send, const S: bool> Send for Lock<T, S> {}
// SAFETY: Only a locked guard grants access to T.
unsafe impl<T: Send, const S: bool> Sync for Lock<T, S> {}
impl<T, const S: bool> Lock<T, S> {
    pub fn new(value: T) -> Result<Self, i32> {
        Self::new_with_class(value, LockClass::Backend)
    }
    pub(super) fn new_with_class(value: T, class: LockClass) -> Result<Self, i32> {
        // SAFETY: C returns an initialized opaque lock or null.
        let raw = NonNull::new(unsafe { sys::tio_c_lock_new(S, class as u32) }).ok_or(ENOMEM)?;
        Ok(Self {
            raw,
            value: UnsafeCell::new(value),
        })
    }

    pub fn lock(&self) -> Guard<'_, T, S> {
        // SAFETY: The lock lives for the returned guard's borrow.
        let flags = unsafe { sys::tio_c_lock(self.raw.as_ptr(), S) };
        Guard {
            lock: self,
            flags,
            not_send: PhantomData,
        }
    }
}

impl<T, const S: bool> Drop for Lock<T, S> {
    fn drop(&mut self) {
        // SAFETY: Exclusive ownership ensures no live guards.
        unsafe { sys::tio_c_lock_free(self.raw.as_ptr()) }
    }
}

pub struct Guard<'a, T, const S: bool> {
    lock: &'a Lock<T, S>,
    flags: usize,
    not_send: PhantomData<*mut ()>,
}

impl<T, const S: bool> Deref for Guard<'_, T, S> {
    type Target = T;
    fn deref(&self) -> &T {
        // SAFETY: Guard holds the lock for this borrow.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T, const S: bool> DerefMut for Guard<'_, T, S> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: Exclusive guard borrow while the lock is held.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T, const S: bool> Drop for Guard<'_, T, S> {
    fn drop(&mut self) {
        // SAFETY: Matching acquisition, on the same thread with saved IRQ flags.
        unsafe { sys::tio_c_unlock(self.lock.raw.as_ptr(), S, self.flags) }
    }
}
