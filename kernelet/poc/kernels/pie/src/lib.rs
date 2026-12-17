// SPDX-License-Identifier: MPL-2.0

//! Checks that concurrent instances of one PIE image have independent state.
//! The host checks the physical backing of the image mappings; this kernel
//! checks the references and initialized and zero-initialized data they expose.

#![no_std]
#![deny(unsafe_code)]

use core::{
    hint::{black_box, spin_loop},
    sync::atomic::{AtomicU64, Ordering},
};

use ostd::{
    boot::boot_info,
    mm::PAGE_SIZE,
    power::{poweroff, ExitCode},
    prelude::*,
};

const WORDS_PER_PAGE: usize = PAGE_SIZE / size_of::<u64>();
const INITIAL: u64 = 0x1357_2468_9abc_def0;
static INITIALIZED: AtomicU64 = AtomicU64::new(INITIAL);
static ZEROED: AtomicU64 = AtomicU64::new(0);

// Exercise both the page-aligned tail allocation and relocation of a
// pointer inside the template before it is copied to the carrier.
#[repr(align(4096))]
#[derive(Clone, Copy)]
struct Page([u64; WORDS_PER_PAGE]);

ostd::cpu_local_cell! {
    static LOCAL_REF: &'static AtomicU64 = &INITIALIZED;
    static LOCAL_PAGE: Page = Page([INITIAL; WORDS_PER_PAGE]);
    static LOCAL_ID: u64 = 0;
}

struct References {
    initialized: &'static AtomicU64,
    zeroed: &'static AtomicU64,
    transform: fn(u64) -> u64,
}

// These pointers require per-instance relocation. `black_box` at the use sites
// prevents the optimizer from replacing the table accesses with direct ones.
static REFERENCES: References = References {
    initialized: &INITIALIZED,
    zeroed: &ZEROED,
    transform,
};

#[inline(never)]
fn transform(value: u64) -> u64 {
    value.rotate_left(13) ^ INITIAL
}

#[ostd::main]
pub fn main() {
    let id: u64 = boot_info().kernel_cmdline.parse().expect("instance id");
    assert!(id != 0);
    assert_eq!(
        boot_info().initramfs,
        Some(boot_info().kernel_cmdline.as_bytes())
    );
    let refs = black_box(&REFERENCES);
    assert!(core::ptr::eq(refs.initialized, &INITIALIZED));
    assert!(core::ptr::eq(refs.zeroed, &ZEROED));
    assert!(core::ptr::fn_addr_eq(
        refs.transform,
        transform as fn(u64) -> u64
    ));
    assert_eq!(refs.initialized.load(Ordering::SeqCst), INITIAL);
    assert_eq!(refs.zeroed.load(Ordering::SeqCst), 0);
    assert_eq!((refs.transform)(id), transform(id));
    assert!(core::ptr::eq(LOCAL_REF.load(), &INITIALIZED));
    assert_eq!(LOCAL_ID.load(), 0);
    LOCAL_ID.store(id);
    let mut page = LOCAL_PAGE.load();
    assert!(page.0.iter().all(|v| *v == INITIAL));
    *page.0.last_mut().unwrap() = id;
    LOCAL_PAGE.store(page);
    refs.initialized.store(id, Ordering::SeqCst);
    println!("PIE-CHECK id={} ready fresh-data relocated-pointers", id);

    let mut next = ostd::time::now_ns();
    let mut expected = 0;
    loop {
        let refs = black_box(&REFERENCES);
        if LOCAL_ID.load() != id
            || LOCAL_REF.load().load(Ordering::SeqCst) != id
            || LOCAL_PAGE.load().0.last() != Some(&id)
            || refs.initialized.load(Ordering::SeqCst) != id
            || refs.zeroed.load(Ordering::SeqCst) != expected
            || (refs.transform)(id) != transform(id)
        {
            println!("PIE-CHECK id={} FAIL private-state", id);
            poweroff(ExitCode::Failure);
        }
        expected += 1;
        refs.zeroed.store(expected, Ordering::SeqCst);
        println!("PIE-CHECK id={} progress={}", id, expected);
        next += 50_000_000;
        while ostd::time::now_ns() < next {
            spin_loop();
        }
    }
}
