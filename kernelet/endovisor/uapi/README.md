# Endovisor userspace ABI

`endovisor.h` defines the ioctl request numbers and layouts exchanged between Linux host processes and the endovisor module.
It defines `KLET_VERSION` for both the UAPI and the image ABI.
The shared Cargo build script `version.rs` reads that value for vOSTD and `runkl-sandbox`.

`klet_vsock.h` defines the fixed-width `/dev/klet-vsock` stream endpoint ioctls, readiness, error, permission, and lifetime contracts. It uses the same experimental `KLET_VERSION`.
