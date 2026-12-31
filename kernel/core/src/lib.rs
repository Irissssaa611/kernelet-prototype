// SPDX-License-Identifier: MPL-2.0

//! The core of the Asterinas kernel.
//!
//! This crate implements the Linux ABI and the core kernel mechanisms.

#![no_std]
#![deny(unsafe_code)]
#![feature(alloc_io)]
// Only the display-backed virtual terminal allocates its terminals with array::try_from_fn.
#![cfg_attr(not(feature = "kernelet"), feature(array_try_from_fn))]
#![feature(associated_type_defaults)]
#![feature(btree_cursors)]
#![feature(format_args_nl)]
#![feature(ip_as_octets)]
#![feature(linked_list_cursors)]
#![feature(linked_list_retain)]
#![feature(panic_can_unwind)]
#![feature(min_specialization)]
#![feature(thin_box)]
#![feature(unique_rc_arc)]
#![feature(custom_inner_attributes)]

// Task, frame and address-space types must all come from the same OSTD implementation.
#[cfg(any(
    all(feature = "kernelet", feature = "native"),
    not(any(feature = "kernelet", feature = "native"))
))]
compile_error!("aster-core requires exactly one execution backend: native or kernelet");

extern crate alloc;
extern crate lru;
#[macro_use]
extern crate getset;
#[macro_use]
extern crate ostd_pod;

// Set this crate's log prefix for `ostd::log`.
macro_rules! __log_prefix {
    () => {
        ""
    };
}

#[cfg_attr(target_arch = "x86_64", path = "arch/x86/mod.rs")]
#[cfg_attr(target_arch = "riscv64", path = "arch/riscv/mod.rs")]
#[cfg_attr(target_arch = "loongarch64", path = "arch/loongarch/mod.rs")]
#[cfg_attr(target_arch = "aarch64", path = "arch/arm/mod.rs")]
mod arch;

pub mod context;
mod cpu;
pub mod device;
// The native boot sequence enumerates input devices. The sandbox receives console bytes from the host.
#[cfg(not(feature = "kernelet"))]
mod driver;
pub mod error;
pub mod events;
pub mod fs;
mod init;
mod ipc;
mod net;
pub mod power;
pub mod prelude;
pub mod process;
mod sched;
pub mod security;
mod syscall;
mod thread;
mod time;
#[cfg(feature = "kernelet")]
// This integration uses aster-core kernel threads and socket internals.
// Lower-layer components cannot depend on those scheduling and socket APIs.
#[path = "../../../kernelet/asterinas/typedio/mod.rs"]
mod typedio;
pub mod util;
// TODO: Add vDSO support for LoongArch.
#[cfg(not(target_arch = "loongarch64"))]
mod vdso;
pub mod vm;

/// Boots the Asterinas core kernel.
/// The kernelet links aster-core directly; vOSTD needs its image entry here.
#[cfg_attr(feature = "kernelet", ostd::main)]
pub fn boot() {
    init::main();
}
