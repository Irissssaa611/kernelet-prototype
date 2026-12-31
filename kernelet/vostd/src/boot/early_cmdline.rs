// SPDX-License-Identifier: MPL-2.0

use crate::log::LevelFilter;

/// The early command line arguments.
///
/// [`crate::early_cmdline_parser`] can be used to specify how this is parsed
/// from the kernel command line. If it is not specified, we will use the
/// default values (see the field documentation).
pub struct EarlyCmdline {
    /// The log level filter.
    ///
    /// The default value is [`LevelFilter::Debug`].
    pub log_level: LevelFilter,
    /// The early-console setting supplied by the kernel's command-line parser.
    /// vOSTD routes its early diagnostics to the endovisor log.
    pub has_early_console: bool,
    /// The shared kernel parser supplies this setting. vOSTD receives
    /// usable memory from the host and does not need to accept it.
    pub accept_memory_mode: AcceptMemoryMode,
}

/// The mode used to accept unaccepted physical memory.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AcceptMemoryMode {
    /// Accept memory on demand.
    Lazy,
    /// Accept all memory during boot.
    Eager,
}

#[linkage = "weak"]
// SAFETY: The name does not collide with other symbols.
#[unsafe(no_mangle)]
fn __early_cmdline_parser(_cmdline: &str) -> EarlyCmdline {
    EarlyCmdline {
        log_level: LevelFilter::Debug,
        has_early_console: true,
        accept_memory_mode: AcceptMemoryMode::Lazy,
    }
}

pub(crate) fn parse(cmdline: &str) -> EarlyCmdline {
    __early_cmdline_parser(cmdline)
}
