// SPDX-License-Identifier: MPL-2.0

//! Asterinas frontends for holder-configured TypedIO attachments.

mod block;
mod selftest;

pub(crate) fn init() {
    block::init();
    crate::net::socket::vsock::init();
}
