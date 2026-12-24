// SPDX-License-Identifier: MPL-2.0

//! Exercises the shared OSTD panic API on a kernelet task stack.
//! Build this same kernel with both panic strategies using `make panic-test`.

#![no_std]
#![deny(unsafe_code)]
#![feature(panic_can_unwind)]

extern crate alloc;

use alloc::boxed::Box;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use ostd::{
    boot::boot_info,
    mm::{Frame, FrameAllocOptions, PAGE_SIZE, frame::allocator},
    panic::{abort, begin_panic, catch_unwind, print_stack_trace},
    power::{ExitCode, poweroff},
    prelude::*,
    task::TaskOptions,
};

static EXPECTED_PANIC: AtomicBool = AtomicBool::new(false);
static DROPS: AtomicUsize = AtomicUsize::new(0);

struct DropProbe;

impl Drop for DropProbe {
    fn drop(&mut self) {
        DROPS.fetch_add(1, Ordering::Relaxed);
        println!("PANIC-CHECK drop");
    }
}

// Assertion failures always terminate the test, even in the unwind build.
#[ostd::panic_handler]
fn handle_panic(info: &core::panic::PanicInfo) -> ! {
    if !EXPECTED_PANIC.swap(false, Ordering::Relaxed) {
        println!("PANIC-CHECK FAIL: {}", info);
        abort();
    }
    println!("PANIC-CHECK handler");
    if cfg!(panic = "unwind") && info.can_unwind() {
        begin_panic(Box::new(42_u32));
    }
    println!("PANIC-CHECK abort");
    abort();
}

#[inline(never)]
fn raise_panic() {
    let _probe = DropProbe;
    EXPECTED_PANIC.store(true, Ordering::Relaxed);
    panic!("intentional panic");
}

fn check_segment_unwind() {
    static META_DROPS: AtomicUsize = AtomicUsize::new(0);

    struct PageTag(Option<usize>);
    ostd::impl_frame_meta_for!(PageTag);

    impl Drop for PageTag {
        fn drop(&mut self) {
            if let Some(previous) = self.0 {
                assert!(Frame::from_unused(previous, ()).is_err());
            }
            META_DROPS.fetch_add(1, Ordering::Relaxed);
        }
    }

    for panic_at in [0, 2] {
        let before = allocator::frames_in_use();
        let mut initialized = 0;
        let payload = catch_unwind(|| {
            FrameAllocOptions::new().alloc_segment_with(5, |addr| {
                assert!(Frame::from_unused(addr, ()).is_err());
                assert!(Frame::from_unused(addr + PAGE_SIZE, ()).is_err());
                if initialized == panic_at {
                    EXPECTED_PANIC.store(true, Ordering::Relaxed);
                    panic!("intentional panic during frame initialization");
                }
                initialized += 1;
                PageTag((initialized > 1).then(|| addr - PAGE_SIZE))
            })
        })
        .expect_err("metadata panic must be caught");
        assert_eq!(*payload.downcast::<u32>().unwrap(), 42);
        assert_eq!(initialized, panic_at);
        assert_eq!(META_DROPS.swap(0, Ordering::Relaxed), initialized);
        assert_eq!(allocator::frames_in_use(), before);
        println!(
            "PANIC-CHECK recovered segment after {} initialized frames",
            initialized
        );
    }
}

fn check() {
    assert!(ostd::task::Task::current().is_some());
    if boot_info().kernel_cmdline == "irq-overflow" {
        // Exercise the actual 31-bit limit without allocating a stack of guards.
        const MAX_IRQ_GUARDS: u32 = (1 << 31) - 1;
        for _ in 0..MAX_IRQ_GUARDS {
            core::mem::forget(ostd::irq::disable_local());
        }
        ostd::early_println!("PANIC-CHECK IRQ guard count saturated");
        let _overflow = ostd::irq::disable_local();
        // A successful exit tells the checker that the extra guard was accepted.
        poweroff(ExitCode::Success);
    }
    assert_eq!(catch_unwind(|| 7).unwrap(), 7);
    println!("PANIC-CHECK normal-return");
    // Exercise FDE lookup and backtracing in both strategies, independently of
    // whether the panic policy permits recovery.
    print_stack_trace();
    if boot_info().kernel_cmdline == "abort" {
        println!("PANIC-CHECK explicit-abort");
        abort();
    }
    for expected_drops in 1..=2 {
        let payload = catch_unwind(raise_panic).expect_err("panic must be caught");
        assert_eq!(*payload.downcast::<u32>().unwrap(), 42);
        assert_eq!(DROPS.load(Ordering::Relaxed), expected_drops);
    }
    println!("PANIC-CHECK recovered twice with destructors");
    check_segment_unwind();
    poweroff(ExitCode::Success);
}

/// Runs the checks after switching to a normal kernelet task stack.
#[ostd::main]
pub fn main() {
    TaskOptions::new(check).spawn().unwrap();
}
