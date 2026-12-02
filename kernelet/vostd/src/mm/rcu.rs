// SPDX-License-Identifier: MPL-2.0

//! A minimal RCU for tenant memory: read sections around lockless copies, and
//! a grace period before an unmapped frame is released.
//!
//! A reader walks a page table and uses the direct-map alias of its frame.
//! Each vCPU publishes an odd sequence number until its reader leaves. Local
//! virtual IRQs stay masked during the walk and copy so that IRQ handlers
//! cannot nest another read section. After removing a mapping or restricting
//! its permissions, the writer waits for readers that observed the old entry.
//!
//! A read section is a few hundred nanoseconds (one page's walk and copy), so
//! the wait is short unless Linux has descheduled the reader's carrier, in
//! which case the waiter tells the host it is spinning (`vcpu_on_spin`).

use core::sync::atomic::{AtomicU64, Ordering};

use crate::{cpu::MAX_CPUS, irq::disable_local, util::id_set::Id};

const POLLS_PER_ON_SPIN: u32 = 1000;

static SEQ: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// How many grace periods were waited for, and how many of them found a
/// reader to wait for. For the tests.
pub(crate) static GRACE_PERIODS: AtomicU64 = AtomicU64::new(0);
pub(crate) static GRACE_WAITS: AtomicU64 = AtomicU64::new(0);

/// Runs `f` inside a read section on this virtual CPU.
#[inline]
pub(crate) fn read<R>(f: impl FnOnce() -> R) -> R {
    let guard = disable_local();
    let v = crate::cpu::CpuId::current_racy().as_usize();
    // Odd: inside. Sequentially consistent, so that a grace period that
    // started after a page-table entry was cleared either sees this or this
    // section's walk sees the cleared entry.
    SEQ[v].fetch_add(1, Ordering::SeqCst);
    let r = f();
    SEQ[v].fetch_add(1, Ordering::Release);
    drop(guard);
    r
}

/// Waits until every read section that was in progress when this was called
/// has ended.
///
/// Writers call this outside any read section.
pub(crate) fn synchronize() {
    GRACE_PERIODS.fetch_add(1, Ordering::Relaxed);
    // Publish the preceding page-table change before sampling the readers.
    // Readers publish their entry before observing the page table.
    core::sync::atomic::fence(Ordering::SeqCst);
    let n = crate::cpu::num_cpus().min(MAX_CPUS);
    for seq in &SEQ[..n] {
        let s = seq.load(Ordering::SeqCst);
        if s & 1 == 0 {
            continue;
        }
        GRACE_WAITS.fetch_add(1, Ordering::Relaxed);
        let mut spins: u32 = 0;
        while seq.load(Ordering::Acquire) == s {
            core::hint::spin_loop();
            spins += 1;
            if spins == POLLS_PER_ON_SPIN {
                spins = 0;
                crate::vcpu::on_spin();
            }
        }
    }
}
