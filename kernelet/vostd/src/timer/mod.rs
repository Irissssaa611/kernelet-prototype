// SPDX-License-Identifier: MPL-2.0

//! The timer support.
//!
//! Ported from real OSTD. The tick is the endovisor's per-processor watch timer,
//! delivered to the kernelet as a TICK virtual interrupt, so a virtual CPU that
//! the host has descheduled gets no ticks at all. That is why [`Jiffies`] is
//! *computed from the clock* here rather than counted: a scheduler that counted
//! ticks would think a descheduled vCPU had stopped time.

mod jiffies;

use alloc::{boxed::Box, vec::Vec};
use core::cell::{Cell, RefCell};

pub use jiffies::Jiffies;

use crate::{cpu_local, irq};

/// The timer frequency in Hz.
pub const TIMER_FREQ: u64 = 1000;

type InterruptCallback = Box<dyn Fn(u64) + Sync + Send>;

cpu_local! {
    static CURRENT_SAMPLES: Cell<u64> = Cell::new(0);
    static INTERRUPT_CALLBACKS: RefCell<Vec<InterruptCallback>> = RefCell::new(Vec::new());
}

/// Registers a function to run when a timer interrupt is delivered to this CPU.
pub fn register_callback_on_cpu<F>(func: F)
where
    F: Fn() + Sync + Send + 'static,
{
    register_counted_callback_on_cpu(move |_| func());
}

/// Registers a callback receiving the number of timer samples from the
/// interrupted privilege level. An idle wake carries zero CPU-time samples.
pub fn register_counted_callback_on_cpu<F>(func: F)
where
    F: Fn(u64) + Sync + Send + 'static,
{
    let irq_guard = irq::disable_local();
    INTERRUPT_CALLBACKS
        .get_with(&irq_guard)
        .borrow_mut()
        .push(Box::new(func));
}

/// Returns the sample count for the timer callback running on this vCPU.
pub fn current_sample_count() -> u64 {
    CURRENT_SAMPLES.get_with(&irq::disable_local()).get()
}

/// Runs this virtual CPU's tick callbacks. Called from the virtual-interrupt
/// upcall, which is this machine's timer interrupt.
pub(crate) fn call_timer_callback_functions(samples: u64) {
    let irq_guard = irq::disable_local();

    let callbacks_guard = INTERRUPT_CALLBACKS.get_with(&irq_guard);
    // A callback may itself want the list (it must not), so failure to borrow is
    // silent rather than a panic in an interrupt handler.
    if let Ok(callbacks) = callbacks_guard.try_borrow() {
        let current = CURRENT_SAMPLES.get_with(&irq_guard);
        let previous = current.replace(samples);
        for callback in callbacks.iter() {
            (callback)(samples);
        }
        current.set(previous);
    };
}
