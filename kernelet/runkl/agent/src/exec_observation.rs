// SPDX-License-Identifier: MPL-2.0

//! Confirm a child's successful exec through the guest control ioctl.

use std::{io, os::fd::AsRawFd};

use runkl_protocol as wire;

use crate::{Channel, GateState, StartGate, check, spec};

impl StartGate {
    /// Queries the kernel commit point while the workload's PID is still reserved.
    /// Closing a socket alone cannot distinguish a successful exec from death by signal.
    pub(super) fn confirm_exec(&mut self, control: &mut Channel, pid: i32) -> io::Result<()> {
        const QUERY_WORKLOAD_EXEC: libc::c_ulong = 0x5201;
        // SAFETY: this guest control ioctl takes only the scalar PID of our unreaped child.
        let result = check(unsafe {
            libc::ioctl(
                control.file.as_raw_fd(),
                QUERY_WORKLOAD_EXEC,
                pid as libc::c_ulong,
            )
        });
        match result {
            Ok(0) => return Ok(()),
            Ok(1) => control.queue(wire::STARTED, &[])?,
            Err(e) if e.raw_os_error() == Some(libc::ECANCELED) => {
                control.queue(wire::ERROR, b"workload terminated before exec")?
            }
            Err(e) => return Err(e),
            Ok(_) => return Err(spec::invalid("invalid exec observation")),
        }
        self.state = GateState::Closed;
        Ok(())
    }
}
