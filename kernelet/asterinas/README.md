# Asterinas kernelet port

With the `kernelet` Cargo feature enabled, the Asterinas kernel and the [Kernelet allocators](../allocators/README.md) include the Rust modules in this directory. For example, the [TTY subsystem](../../kernel/core/src/device/tty/mod.rs) uses [`console.rs`](console.rs) to connect the guest serial TTY to the endovisor console through vOSTD.

[`aster-core`](../../kernel/core/src/vm/mod.rs) registers the OSDK frame and heap allocators. [`memory.rs`](memory.rs) reports the sandbox capacity after reserving frame metadata. Current and peak usage include heap pages. The `Slab` field in `/proc/meminfo` counts the pages committed to slab caches. [`cpu_local_allocator.rs`](cpu_local_allocator.rs) supplies dynamically allocated per-vCPU storage.

The other modules handle guest wall-clock calibration and initramfs unpacking.

Kernelets use [Asterinas devpts](../../kernel/core/src/fs/fs_impls/devpts/) directly. Each mount creates a separate instance and ignores `newinstance`, `ptmxmode`, `mode` and `gid`. A mount with `ptmxmode=0600` can succeed while `ptmx` retains the broader mode `0666`. New PTY slaves have mode `0620` and GID `0`. [runkl](../book/src/runkl/limitation.md#devpts-mount-options) sets only the slave's owner UID.

For build and boot commands, see the [Kernelet README](../README.md#running-directly-on-the-host).

The [TypedIO frontends](typedio/README.md) supply Block devices beginning at `/dev/vda` and `AF_VSOCK` stream sockets for kernelet builds.
