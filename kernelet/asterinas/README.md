# Asterinas kernelet port

This directory contains the Rust modules that adapt the Asterinas guest kernel to run as a kernelet.
With the `kernelet` Cargo feature enabled, the owning subsystems in `kernel/` and the OSDK heap allocator include these sources with `#[path]` declarations and compile them into the guest kernel image.
For example, the TTY subsystem uses `console.rs` to connect the guest serial TTY to the endovisor console through vOSTD. [TTY integration](../../kernel/core/src/device/tty/mod.rs) · [Console adapter](console.rs)

The other modules handle guest wall-clock calibration, memory accounting, per-vCPU storage, initramfs unpacking, and devpts mount permissions.
The guest agent uses the devices implemented in `agent_channels.rs` to exchange data with the host and query whether a workload has executed its program.

For build and boot commands, see the [Kernelet README](../README.md#running-directly-on-the-host).
