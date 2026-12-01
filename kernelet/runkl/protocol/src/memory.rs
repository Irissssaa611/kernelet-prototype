// SPDX-License-Identifier: MPL-2.0

//! Limits used by the host snapshot packer and sandbox launch interface.

/// Minimum grant for booting the kernel and guest agent.
pub const MIN_GUEST_MEMORY_BYTES: u64 = 256 << 20;
/// Maximum sandbox grant supported by the endovisor UAPI.
pub const MAX_GUEST_MEMORY_BYTES: u64 = 4 << 30;
