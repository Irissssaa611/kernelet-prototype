// SPDX-License-Identifier: MPL-2.0

use crate::{net::socket::util::SocketAddr, prelude::*};

/// A vsock socket address.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct VsockSocketAddr {
    pub cid: u32,
    pub port: u32,
}

impl TryFrom<SocketAddr> for VsockSocketAddr {
    type Error = Error;

    fn try_from(value: SocketAddr) -> Result<Self> {
        let SocketAddr::Vsock(addr) = value else {
            return Err(errno!(EINVAL, "the socket address is not vsock"));
        };

        Ok(addr)
    }
}

impl From<VsockSocketAddr> for SocketAddr {
    fn from(value: VsockSocketAddr) -> Self {
        SocketAddr::Vsock(value)
    }
}

/// Linux sockaddr_vm wildcard CID.
pub(super) const VMADDR_CID_ANY: u32 = u32::MAX;
/// Linux host context ID.
#[cfg(not(feature = "kernelet"))]
pub(super) const VMADDR_CID_HOST: u32 = 2;
/// Linux sockaddr_vm wildcard port.
pub(super) const VMADDR_PORT_ANY: u32 = u32::MAX;
/// First port allocated automatically by either transport.
pub(super) const EPHEMERAL_PORT_START: u32 = 49152;

#[cfg(not(feature = "kernelet"))]
pub(super) const UNSPECIFIED_VSOCK_ADDR: VsockSocketAddr = VsockSocketAddr {
    cid: VMADDR_CID_ANY,
    port: VMADDR_PORT_ANY,
};
