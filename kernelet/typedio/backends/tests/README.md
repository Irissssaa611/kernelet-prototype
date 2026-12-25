# Vsock native tests

`vsock.rs` exercises the safe router and host socket interface with the core's process-local C shims. Run `cargo test --offline -p typed_io_backends --test vsock -- --nocapture` from the TypedIO workspace.
