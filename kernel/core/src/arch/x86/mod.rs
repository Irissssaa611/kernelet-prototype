// SPDX-License-Identifier: MPL-2.0

pub(crate) mod cpu;
// The sandbox boots without ACPI tables or access to the machine reset port.
#[cfg(not(feature = "kernelet"))]
mod power;
pub(crate) mod ptrace;
pub(crate) mod signal;

pub(crate) fn init() {
    // Only a native kernel installs the ACPI machine power handlers.
    #[cfg(not(feature = "kernelet"))]
    power::init();
    ptrace::init();
}
