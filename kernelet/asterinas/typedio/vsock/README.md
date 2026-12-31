# TypedIO Vsock frontend

`mod.rs` implements `AF_VSOCK` stream socket operations and options. `transport.rs` discovers the attachment and runs a control worker for handshakes, deadlines, and abandoned attempts. `connected.rs` implements payload I/O, readiness, and adaptive waiting with independent transmit/receive locks. Pipe IRQ callbacks wake socket pollers directly; payload does not traverse the control worker.

Established I/O retains a connection under the socket-state lock, then releases it before taking a direction lock. Callbacks take neither socket nor direction locks. Notifications are demand-driven and one-shot, including renewal after short I/O on polled sockets. [TypedIO Vsock](../../../book/src/typedio/vsock.md) owns the protocol, locking, compatibility, and waiting contracts; [Byte pipes](../../../book/src/typedio/byte-pipes.md) defines copies and partial-fault behavior.

Guest adaptive spinning is capped at 20 microseconds per retry window; a call may enter several windows. Zero socket timeouts mean no deadline and do not disable spinning. `typedio_vsock_spin=0`, exposed as `ASTER_VSOCK_SPIN=0`, disables it. The [endovisor README](../../../endovisor/README.md) documents host controls.

Run the guest/host regression fixture with `make typedio-vsock-test` from `kernelet/`. [Performance results](../../../book/src/typedio/performance-results.md) records measurements; the [userspace README](../../../endovisor/userspace/README.md) describes benchmark commands.

Contiguous user transfers use `PIPE_COPY`, continuing across resolvable faults with multiple host calls. An unresolvable fault returns the committed prefix or `EFAULT` if none moved; kernel buffers and vectors use reserve/copy/commit. Short peeks request data beyond the currently queued bytes rather than immediately notifying the same bytes again.
