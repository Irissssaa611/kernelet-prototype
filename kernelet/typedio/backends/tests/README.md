# Vsock native tests

`vsock.rs` exercises the safe router and host socket interface with the core’s process-local C shims. Run `cargo test --offline -p typed-io-backends --test vsock -- --nocapture` from the TypedIO workspace.

Regressions cover short-I/O one-shot requests only after polling, immediate readiness reports, listener accept rearming, all local/peer shutdown combinations, and cancelled posted receives completing and releasing queue quota without control traffic.

Quota isolation saturates one guest’s 128-flow budget and rejects the next flow, then verifies another guest and host loopback remain usable.
