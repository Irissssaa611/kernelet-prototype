// SPDX-License-Identifier: MPL-2.0

//! Synchronization primitives.

mod guard;
mod mutex;
// The native frame allocator uses the crate-private RcuDrop::into_inner.
// vOSTD retains that shared RCU source and uses its own allocator.
#[allow(dead_code)]
mod rcu;
mod rwarc;
mod rwlock;
mod rwmutex;
mod spin;
pub(crate) use self::spin::r2;
mod wait;

pub(crate) use rcu::finish_grace_period;

pub use self::{
    guard::{GuardTransfer, LocalIrqDisabled, PreemptDisabled, SpinGuardian, WriteIrqDisabled},
    mutex::{Mutex, MutexGuard},
    rcu::{non_null, Rcu, RcuDrop, RcuOption, RcuOptionReadGuard, RcuReadGuard},
    rwarc::{RoArc, RwArc},
    rwlock::{RwLock, RwLockReadGuard, RwLockUpgradeableGuard, RwLockWriteGuard},
    rwmutex::{RwMutex, RwMutexReadGuard, RwMutexUpgradeableGuard, RwMutexWriteGuard},
    spin::{SpinLock, SpinLockGuard},
    wait::{WaitQueue, Waiter, Waker},
};

pub(crate) fn init() {
    rcu::init();
}
