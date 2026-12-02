// SPDX-License-Identifier: MPL-2.0

//! Misc devices.
//!
//! Character device with major number 10.

use device_id::MajorId;
use spin::Once;

use super::registry::char::{MajorIdOwner, acquire_major};

// The hwrng device reads the VirtIO entropy device, which the sandbox does not expose.
#[cfg(not(feature = "kernelet"))]
mod hwrng;
// The endovisor exposes runtime-only channels to the guest init process.
#[cfg(feature = "kernelet")]
#[path = "../../../../../kernelet/asterinas/agent_channels.rs"]
mod agent_channels;
#[cfg(all(target_arch = "x86_64", feature = "cvm_guest"))]
pub(crate) mod tdxguest;

static MISC_MAJOR: Once<MajorIdOwner> = Once::new();

pub(super) fn init_in_first_kthread() {
    MISC_MAJOR.call_once(|| acquire_major(MajorId::new(10), "misc").unwrap());

    // Only kernelets have an endovisor service table.
    #[cfg(feature = "kernelet")]
    agent_channels::init();

    // Register /dev/hwrng only on platforms that can supply the VirtIO entropy backend.
    #[cfg(not(feature = "kernelet"))]
    hwrng::init_in_first_kthread();

    #[cfg(all(target_arch = "x86_64", feature = "cvm_guest"))]
    ostd::if_tdx_enabled!({
        tdxguest::init().unwrap();
    });
}
