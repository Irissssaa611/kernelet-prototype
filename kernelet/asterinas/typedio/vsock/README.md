# TypedIO Vsock frontend

`mod.rs` implements AF_VSOCK stream socket operations and socket options.
`transport.rs` discovers the boot attachment, posts receive-event requests on one
queue and sends ordered control messages on another. A bounded worker handles
handshakes, deadlines, and abandoned attempts. `connected.rs` owns independent
transmit and receive locks and wakes the socket's pollee directly from bounded
pipe IRQ callbacks. Payload never traverses the control worker.

Lock order is socket state, then the control registry. Control dispatch releases
the registry before acquiring a socket. Established I/O clones the connection
under the socket lock, releases that lock, and locks only its own direction.
IRQ callbacks acquire neither socket nor direction locks. Close stops host
notification before unregistering its IRQ callback. Accepted sockets retain the
listener's port binding until their final close.

Ordinary contiguous send/recv uses PIPE_COPY: reserve, one user-memory copy,
and commit in one host service (up to 1 MiB). Faults return a committed prefix;
zero-progress resolvable faults run through vOSTD's fault handler and retry.
Vectored I/O and kernel buffers use PIPE_RESERVE, VM copy, and PIPE_COMMIT;
the VM copy currently makes one user_access call per 64 KiB per vector.
Up to two claims cover a wrapped ring; calls return partial progress
before waiting again. Peeks use one claim and commit zero. Readiness queries use
PIPE_READINESS and do not reserve storage. Ordinary interest remains enabled
because Pollee exposes no subscriber count; notifications visit only registered
observers. A failed producer commit does not count as sent bytes; bytes already
copied to a receiver count as progress even if reset rejects the final commit.

The host endpoint registry uses fixed separately locked slots with monotonically
increasing IDs, so established traffic does not acquire its shared registry
lock. Synchronous service copies rely on carriers stopping before instance
detach; asynchronous notification and page pinning retain their route lock.
No runtime throughput measurements were possible in the implementation sandbox.
For a resident 1 MiB contiguous transfer, service count falls from 18 (reserve,
16 user_access chunks, commit) to one, before readiness/notification overhead.

Each readiness poll samples two pipe snapshots. A delivered pipe IRQ takes and
rearms both roles (four metadata calls); it only wakes matching registered
pollers. Ordinary interest remains enabled even without pollers, so an idle
socket can still incur an IRQ. Buffer-size options store hints but cannot resize
the host's fixed rings. MSG_WAITALL, OOB data, and SIGPIPE generation are not
implemented; the current native Vsock implementation also lacks SIGPIPE.
