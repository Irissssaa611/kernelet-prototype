# Vsock router

The router’s module comment states lock ordering. Its implementation is split across:

- `mod.rs`: router construction, attachment, and bounded tables.
- `connected.rs`: duplex streams, direction locks, and readiness demands.
- `host_socket.rs`: host socket operations and cold connection acquisition.
- `state.rs`: flow admission, control transitions, and posted events.
- `backend.rs`: guest request dispatch and detach.

The C adapter caches a strong `Connected` reference when a host socket connects or is accepted. Established reads, writes, demand registration, poll, and reset use that reference directly without the router mutex or socket-table lookup. Direction locks serialize copies; the router mutex remains on cold socket operations.

The shared endpoint-bearing protocol definitions support both `host` and `image`, using the same endpoint digest. `PipeControl` is host-local. [TypedIO Vsock](../../../../book/src/typedio/vsock.md) defines addressing, attempt epochs, per-attachment flow budgets, lifetime, and demand-driven notification contracts.

From `typedio/`, run `cargo test --offline -p typed-io-backends --test vsock`. Tests cover loopback, cross-kernelet handshake/data, endpoint transfer, cancellation, service validation, detach, attachment-budget isolation, empty accept, and concurrent EOF/write ordering. The [userspace README](../../../../endovisor/userspace/README.md) describes the C adapter’s QEMU test.
