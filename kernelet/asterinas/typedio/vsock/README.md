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
PIPE_READINESS and do not reserve storage. A failed operation requests one
notification before returning EAGAIN or sleeping. A sender requests the smaller
of its remaining length and half the ring capacity; a receiver requests one byte.
Poll requests one byte for each direction it finds unready. Concurrent requests
coalesce at the smaller threshold. Successful I/O invalidates Pollee's readiness
cache. On a socket ever polled with a registered poller, successful short I/O
also requests one byte in the corresponding direction before returning. This
preserves edge-triggered wakeups when the application stops without EAGAIN;
never-polled sockets install no extra demand. Listener control processing
notifies on each established connection, independently of accept attempts. A failed producer commit does not count as
sent bytes; bytes already copied to a receiver count as progress even if reset rejects the final commit.

The host endpoint registry uses fixed separately locked slots with monotonically
increasing IDs, so established traffic does not acquire its shared registry
lock. Synchronous service copies rely on carriers stopping before instance
detach; asynchronous notification and page pinning retain their route lock.
No runtime throughput measurements were possible in the implementation sandbox.
For a resident 1 MiB contiguous transfer, service count falls from 18 (reserve,
16 user_access chunks, commit) to one, before readiness/notification overhead.

Each uncached readiness poll samples two pipe snapshots, then requests any
unready directions. A delivered pipe IRQ takes events and rearms each role in
one call (two calls total), without renewing ordinary demand. Only outstanding
requests and terminal transitions publish events. The callback notifies matching
Pollee observers and never acquires a direction or socket lock.

Blocking I/O registers a Poller before requesting demand. Registration and
publication serialize under the host pipe lock, so a peer that progressed before
the request causes immediate delivery; later progress satisfies the outstanding
request. Event take/rearm preserves concurrent requests. IRQ notification and
local I/O both invalidate the events cache, preventing a cached absence from
hiding newly ready state. Terminal readiness remains observable after event take.

`SPIN_LIMIT_US` in `connected.rs` bounds guest retries at 20 µs (0 disables),
starting at 4 µs per direction. Failed spinning halves the window to zero;
successful retries and quick wakes grow it by 2 µs. No direction lock spans the
retry loop, and it honors guest preemption. Spinning is skipped for nonblocking
calls, zero timeouts, queued guest tasks, and same-CID peers on a single vCPU.
`typedio_vsock_spin=0` in the kernel command line, or `ASTER_VSOCK_SPIN=0` with
the Asterinas runner, disables it. Host limits are documented in the endovisor
README.

Buffer-size options store hints but cannot resize
the host's fixed rings. MSG_WAITALL, OOB data, and SIGPIPE generation are not
implemented; the current native Vsock implementation also lacks SIGPIPE.
