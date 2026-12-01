// SPDX-License-Identifier: MPL-2.0

//! Prepare and identify inputs already delivered to the workload root.

use std::io;

use runkl_protocol::spec::Mount;

use crate::spec::invalid;

#[path = "root_metadata.rs"]
mod root_metadata;

pub(crate) fn prepare() -> io::Result<()> {
    root_metadata::restore()
}

pub(crate) fn imported(m: &Mount) -> io::Result<bool> {
    if m.ty != "bind" {
        return Ok(false);
    }
    if matches!(
        m.dest.as_str(),
        "/etc/resolv.conf" | "/etc/hostname" | "/etc/hosts"
    ) {
        return Ok(true);
    }
    Err(invalid("unsupported guest bind mount"))
}
