# Backend implementation

`lib.rs` exports safe backend modules. `ramdisk.rs` implements a bounded volatile disk; `block.rs` implements file-backed block policy and flush sequencing over the trusted `BlockTarget` adapter; `vsock/` implements CID routing, connection control, and host socket state. All backend policy forbids unsafe Rust. See [the crate README](../README.md) for tests.
