# Linux userspace sandbox operations

The host C executables include `sandbox.h` and link `sandbox.c`. A sandbox handle owns its file descriptor and records forked carrier PIDs for cleanup. The caller owns the system descriptor and the registered image, which can serve several sandboxes. The launcher can attach an initramfs and console before starting carriers and inspect final stats before closing the handle.

The [UAPI header](../uapi/endovisor.h) supplies the ioctl layouts. The [kernel implementation](../sandbox.c) implements creation and descriptor operations. The [Asterinas launcher](../../tools/asterinas/launch-asterinas.c), isolation fixture and [PoC experiments](../../poc/README.md) link this userspace code. The runkl Rust helper calls the same UAPI independently.
