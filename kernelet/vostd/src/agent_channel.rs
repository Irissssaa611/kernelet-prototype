// SPDX-License-Identifier: MPL-2.0

//! Nonblocking byte transfers on the temporary endovisor agent channels.

/// Receives bytes from a runtime-owned channel without blocking.
pub fn agent_read(channel: u64, buf: &mut [u8]) -> i64 {
    // SAFETY: the host writes at most the supplied mutable slice length.
    unsafe { (crate::abi::svc().agent_xfer)(channel, 0, buf.as_mut_ptr(), buf.len() as u64) }
}

/// Sends bytes to a runtime-owned channel without blocking.
pub fn agent_write(channel: u64, buf: &[u8]) -> i64 {
    // SAFETY: a send reads the supplied slice without retaining its address.
    unsafe { (crate::abi::svc().agent_xfer)(channel, 1, buf.as_ptr().cast_mut(), buf.len() as u64) }
}
