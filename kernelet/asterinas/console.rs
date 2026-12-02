// SPDX-License-Identifier: MPL-2.0

//! The guest serial TTY exchanges bytes with the endovisor console.

use alloc::sync::Arc;

use aster_console::{AnyConsoleDevice, ConsoleCallback};
use ostd::mm::VmReader;

use super::serial::serial0_device;
use crate::{device::Device, thread::kernel_thread::ThreadOptions};

#[derive(Debug)]
pub(super) struct SandboxConsole;

impl AnyConsoleDevice for SandboxConsole {
    fn send(&self, bytes: &[u8]) {
        ostd::console::write_bytes(bytes);
    }

    fn register_callback(&self, callback: &'static ConsoleCallback) {
        ThreadOptions::new(move || {
            let mut buf = [0; 64];
            loop {
                let len = ostd::console::read_bytes(&mut buf);
                callback(VmReader::from(&buf[..len]));
            }
        })
        .spawn();
    }
}

pub(super) fn system_console(name: Option<&str>) -> Arc<dyn Device> {
    if let Some(other) = name.filter(|name| *name != "ttyS0") {
        ostd::warn!("'{}' console not found, falling back to 'ttyS0'", other);
    }
    serial0_device()
        .expect("sandbox ttyS0 must be registered before /dev/console")
        .clone()
}
