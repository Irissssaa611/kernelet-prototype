// SPDX-License-Identifier: MPL-2.0

//! Read the guest configuration that the host placed in the bootstrap initramfs.
//! Both sides use the same serialized types from `runkl_protocol::spec`.

use std::{fs::File, io};

use runkl_protocol::spec as protocol;
pub(crate) use runkl_protocol::spec::{Mount, Spec};

/// Tags a rejected configuration value or protocol message as invalid data.
pub(crate) fn invalid(detail: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}

/// Reads and deserializes `/runkl.spec`, enforcing the protocol size limit before parsing.
pub(crate) fn load() -> io::Result<Spec> {
    protocol::read_json(File::open("/runkl.spec")?)
}
