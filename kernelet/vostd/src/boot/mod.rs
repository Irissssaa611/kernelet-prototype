// SPDX-License-Identifier: MPL-2.0

//! Boot-time facilities.

pub mod smp;

use alloc::string::{String, ToString};

use crate::utils::Once;

/// The boot information provided by the host.
pub struct BootInfo {
    /// The kernel command line arguments.
    pub kernel_cmdline: String,
    /// Immutable snapshot supplied by the host before startup.
    pub initramfs: Option<&'static [u8]>,
    /// Wall clock at startup, in nanoseconds since the Unix epoch.
    pub realtime_ns: u64,
    /// TSC value sampled with the host wall clock.
    pub realtime_tsc: u64,
    /// Per-instance seed for the kernel RNG.
    pub rng_seed: [u8; 32],
}

static INFO: Once<BootInfo> = Once::new();

/// Gets the boot information.
pub fn boot_info() -> &'static BootInfo {
    INFO.get().unwrap()
}

/// Publishes the host boot inputs once the heap is available.
pub(crate) fn init(cmdline: &str, initramfs: Option<&'static [u8]>, args: &crate::abi::BootArgs) {
    INFO.call_once(|| BootInfo {
        kernel_cmdline: cmdline.to_string(),
        initramfs,
        realtime_ns: args.realtime_ns,
        realtime_tsc: args.realtime_tsc,
        rng_seed: args.rng_seed,
    });
}

mod early_cmdline;
pub(crate) use early_cmdline::parse as parse_early_cmdline;
pub use early_cmdline::{AcceptMemoryMode, EarlyCmdline};
