# Vsock router

`mod.rs` implements CID routing, posted event requests, connection setup, and the safe host socket state used by `/dev/klet-vsock`. CID 2 is the host; attachments use unique CIDs 3 through UINT32_MAX-1. The factory receives `VsockConfig`, validates it, and assigns `attempt_epoch`. Guest offers must use `(attempt_epoch << 32) | sequence`, with a strictly increasing nonzero 32-bit sequence; exhaustion requires a new attachment. Accept, reject, reset, and shutdown echo the original attempt. This prevents stale controls from matching a reused CID without an unbounded tombstone table.

The router supports 64 live guest contexts, 256 host files, 1024 total flows, and at most 128 flows per context. Each guest has 256 preallocated event slots and 256 posted-receive slots. Admission reserves room for terminal events. Duplicate offers/accepts never replace a live connection. `ConnectReject(Refused | BacklogFull | NoResources)` terminates a pending offer; a missing host listener or full host backlog produces the corresponding error. `ControlSent` acknowledges control processing only. `Failed` has the recipient-oriented flow. Guest listeners own their backlog policy and send accept/reject explicitly.

Each direction uses the smaller peer-configured pipe capacity (default 1 MiB, power of two from 4 KiB to 16 MiB). Allocation is charged to the active accounting scope of the control that accepts the flow: the accepting kernelet for cross-kernelet flows, the submitting kernelet for an offer to a host listener, or the current host task for host loopback. Endpoint registration is provisional until successful POP. Failed transfers and abandoned unread endpoint replies reset surviving peers. The framework calls `Backend::cancelled` after marking cancellation or queue
closure, outside its locks. Vsock immediately drops cancelled posted receives
under a separate spin lock, without taking the router mutex or allocating. The
list has at most 256 entries. Dispatch checks cancellation under that same lock
before retaining a receive, covering callbacks that precede insertion. Completion
POP and queue retirement then release credits and queue-limit charges.

Payload copies use separate transmit/receive locks and no router or pipe metadata lock. Poll uses control snapshots without direction locks. Host notifiers retain their wait records and wake Linux wait queues directly.
A file poll records sticky polling history, including before connection setup.
Short successful reads/writes on polled sockets request one byte of data/space;
never-polled sockets incur no extra request. Requests report already-satisfied
readiness immediately and remain one-shot. A successful accept on a polled
listener requests its next connection edge, reporting immediately if another
connection is already queued. Closed transmit directions report writable because
the next write returns an error without blocking. Local receive shutdown yields EOF; peer receive shutdown yields EPIPE on write. A reset concurrent with a copied prefix rejects publication with ECONNRESET. `detached` removes the route and resets every affected flow without waiting for guest receives.

The endpoint-bearing protocol definitions are currently enabled for the `host` feature. The next image pipe implementation should export `typed_io::{Producer, Consumer}` with the digest recipe in `abi::endpoint_digest`, then enable those same definitions for `image`. `PipeControl` remains host-local and is intentionally not a Message.

Run native coverage with `cargo test --manifest-path kernelet/typedio/Cargo.toml --offline -p typed_io_backends --test vsock -- --nocapture` from the repository root. Tests cover host loopback, cross-kernelet handshake/data, endpoint transfer, service validation, and detach reset. The C adapter's QEMU test is described in `endovisor/userspace/README.md`.
