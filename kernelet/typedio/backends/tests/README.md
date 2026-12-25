# Vsock native tests

`vsock.rs` exercises the safe router and host socket interface with the core's process-local C shims. Run `cargo test --offline -p typed_io_backends --test vsock -- --nocapture` from the TypedIO workspace.

Regressions cover short-I/O one-shot requests only after polling, immediate
readiness reports, listener accept rearming, all local/peer shutdown combinations,
and cancelled posted receives completing and releasing queue quota without control
traffic. The core host tests also check CANCEL returns ENOENT before a completed
request is popped and leaves its reply intact.
