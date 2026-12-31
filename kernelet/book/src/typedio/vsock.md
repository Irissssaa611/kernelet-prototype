# TypedIO Vsock

## Overview

TypedIO Vsock multiplexes stream sockets over a device attachment. An **address** contains a context identifier (CID) and port. A **flow** names source and destination addresses; an **attempt ID** distinguishes one connection setup from another between those addresses. Control messages orient the flow from sender to recipient. The reverse orientation identifies the other side of the same connection.

Asterinas kernelet builds implement `AF_VSOCK` stream sockets through TypedIO. The frontend owns guest port bindings, listeners, accept backlogs, and socket state. A safe host router connects CIDs and creates two generic byte pipes per established connection. Host applications use the character device `/dev/klet-vsock`. Established payload needs one application-to-pipe copy and one pipe-to-application copy, with no forwarding copy through the router.

CID 2 denotes the host. The holder assigns a unique CID from 3 through `u32::MAX - 1` before startup using `KLET_ATTACH_DEVICE`: type `KLET_DEVICE_VSOCK`, `fd = -1`, zero flags, and the CID in `value`. Attachments cannot be added or removed after startup. The launcher exposes this choice as `ASTER_VSOCK_CID`.

For example, an offer from `42:5000` to `7:8000` reaches the listener at CID 7. After acceptance, the backend creates pipes in both directions. Each frontend receives its sending pipe’s producer and its receiving pipe’s consumer. Installing those endpoints completes the local connection setup.

## Protocol types and addressing

*Simplified from `typedio/protocols/src/vsock.rs`.*

```rust
pub struct VsockConfig {
    pub cid: u32,
    pub max_flows: u32,
    pub pipe_capacity: u32,
    pub max_control_queues: u32,
    pub max_control_queue_depth: u32,
    pub attempt_epoch: u32,
}
```

The defaults are 128 flows per context, 1 MiB per direction, two control queues, and maximum queue depth 256. The router accepts power-of-two capacities from 4 KiB through 16 MiB and chooses the smaller peer capacity for both directions. The holder UAPI currently selects only the CID; it does not expose those sizing choices.

The router bounds global state at 64 guest contexts, 256 host socket records, and 8320 flows. The flow table is `(64 + 1) × 128`, reserving room for every guest budget and the host-loopback budget. Guest-to-guest flows count against both participants; same-CID flows count once. The 256 host-socket records and each listener’s backlog are separate host-owned limits, so a host application can still exhaust its own descriptors or fill a shared listener. Each guest context reserves 256 event slots and 256 posted-receive slots. Flow admission accounts for queued events and reserves additional room for terminal events. Actual guest socket capacity also depends on the instance’s shared 256-line IRQ pool: each established guest connection allocates a line. Host-to-guest flows count against the guest attachment’s `max_flows`, while host loopback has a separate 128-flow budget. The guest frontend limits its live port bindings and its pending handshakes to the attachment’s per-context `max_flows` (128 by default) and queues at most 1024 control messages; a bind or connect beyond those limits fails with `ENOBUFS`.

`ContextId(u32)`, `Port(u32)`, and `AttemptId(u64)` wrap the address and correlation fields. `VsockControlMessage` contains `flow`, `attempt`, and `kind`. Control kinds are `ConnectOffer`, `ConnectAccept`, `ConnectReject`, `Shutdown`, and `Reset`; `ShutdownDirection` is `Send`, `Receive`, or `Both` from the sender’s perspective. `VsockRequest` is either `SendControl` or `ReceiveEvent`. Replies distinguish `ControlSent`, `Event`, and `Error`.

*Simplified from `typedio/protocols/src/vsock.rs`.*

```rust
pub enum VsockEvent {
    Control(VsockControlMessage),
    Established {
        flow: Flow,
        attempt: AttemptId,
        tx: Producer,
        rx: Consumer,
    },
    Failed {
        flow: Flow,
        attempt: AttemptId,
        error: VsockError,
    },
}
```

In `Established` and `Failed`, `flow.source` is the peer and `flow.destination` is the recipient. `tx` sends from that recipient; `rx` receives from its peer. `VsockError` distinguishes `Invalid`, `UnknownDestination`, `Refused`, `BacklogFull`, `Duplicate`, `NoResources`, and `Reset`. `ControlSent` acknowledges processing of a control transition, not completion of a pending connect.

The router assigns `attempt_epoch` at attachment creation. Guest offers use `(attempt_epoch << 32) | sequence`, where the nonzero 32-bit sequence increases across the entire attachment and never wraps. The frontend allocates a sequence and queues its offer under the same lock, preserving order between concurrent connects. Exhaustion yields `EOVERFLOW`; a fresh attachment is needed to obtain a new epoch. The router takes epochs from one counter for all CIDs, which advances only when a device is attached and is independent of socket and host-attempt IDs. Successive attachments that reuse a CID therefore get different epochs, and the router keeps no per-CID history after detachment. The counter skips zero and wraps after 2^32 − 1 attachments, when no control from an epoch’s earlier user can still be pending. Host attempts use their own monotonically allocated IDs.

The backend authenticates source CID through `AcceptedRequest::caller`, the instance and attachment supplied by the framework. Address fields alone grant no authority. A flow to the identical source address is invalid. Repeated offers for either orientation of an existing address pair are duplicates; simultaneous open is not merged into one connection. Unknown CIDs fail without establishing a flow. Host loopback and distinct ports in the same guest context use the same routing machinery.

Guest bind accepts the selected local CID or wildcard CID. Port zero or wildcard port selects an ephemeral port, starting at 49152; explicit low ports use Asterinas’s privilege check. Host bind uses zero for an ephemeral port, rejects `u32::MAX`, and relies on device-node permissions instead of a privileged-port namespace.

**Current limitation.** The host permits one Vsock attachment per sandbox, and the guest uses it. There is no wildcard selection across several attachments. The host imposes no per-peer CID access policy beyond access to `/dev/klet-vsock` and possession of the attachment. These are [configuration and UAPI extensions](open-questions.md#vsock-limits-and-host-uapi), not guarantees of the current router.

## Control delivery and connection setup

The guest opens two depth-32 queues, one for control sends and one for posted `ReceiveEvent` requests. A posted receive consumes a request credit but no waiting worker. Separate queues prevent long-lived receives from exhausting send credits. Their common ABI has no queue-role field: the request variant identifies the operation. A single control thread drains both queues, replenishes receives, and sends pending commands through the [drain/rearm handshake](interrupts.md#draining-and-re-enabling-notifications).

One host router mutex serializes control transitions across both peers’ queues. Connection setup proceeds as follows:

1. The initiator records a connecting socket and submits `ConnectOffer` with a fresh attempt ID.
2. A guest recipient reserves listener backlog space and sends `ConnectAccept` or `ConnectReject`. A host listener performs the equivalent admission inside the router. The application need not already be waiting in `accept`.
3. The router creates both pipes and publishes recipient-oriented `Established` events. Pipe allocation failure or rejection removes the flow, resets any created pipes, and sends terminal failure events.
4. Each frontend installs its endpoints. The initiator completes connect; the listener makes its connected child available to `accept`.

Pipe allocation is charged to the active accounting scope of acceptance: the accepting guest for a guest-to-guest flow, the submitting guest for an offer to a host listener, or the host task for host loopback. Both directions use that scope. The backend retains `PipeControl` handles to reset or close roles after endpoints transfer.

Endpoint registration remains provisional until successful `POP`. Failed encoding or abandonment of an unread endpoint reply resets the affected pipes, so a surviving peer cannot continue using an apparently established stream. If guest endpoint installation fails, the frontend sends `Reset`. A late establishment with no live matching attempt closes its received roles and also sends reset. No late event creates a replacement socket.

Reset removes the flow, resets its pipes, removes matching undelivered events from the router, and emits `Failed` to surviving contexts. Closing both roles permits flow reaping on subsequent control processing. Detachment removes the CID route, releases held receives, and resets affected flows without waiting for another guest receive. Active copies retain pipe storage until access ends.

The guest control thread expires connecting or pending accepted attempts after 30 seconds, or when their socket disappears, and sends reset. Its timer tracks the earliest pending handshake; established traffic causes no periodic control-worker wakeup. Socket send/receive timeouts govern application waits separately. A guest connect wait can end while the attempt remains pending, as with nonblocking connect.

When the frontend cancels a posted receive or closes its control queue, the framework calls the router’s `cancelled` callback, and the router completes the cancelled receives at once. Their request credits return when the frontend pops those completions or the queue retires.

**Current limitation.** The host router has no independent handshake-expiry timer. A stalled live guest can retain a host connect attempt until close or detach. A failed endpoint-bearing reply publishes a framework transfer error and resets pipes, but does not immediately inform the router that its flow should retire. These bounded retention and error-delivery gaps remain in [Vsock connection retirement](open-questions.md#vsock-connection-retirement).

## Frontend and backend integration

`../kernel/core/src/net/socket/vsock/mod.rs` selects `asterinas/typedio/vsock/` under the `kernelet` feature, while native builds keep VirtIO. The socket syscall constructs `VsockStreamSocket` for `AF_VSOCK` streams. Boot initialization discovers the attachment and starts control processing. Without an attachment, socket creation returns `EAFNOSUPPORT`.

The guest implements bind, listen, accept, connect, send/receive, shutdown, close, poll/epoll, names, and `SO_ERROR`. Nonblocking connect returns `EINPROGRESS`; readiness and `SO_ERROR` expose its outcome. Application I/O supports partial progress, vectored transfers, peek, nonblocking mode, signal-aware waits, and send/receive timeouts. `MultiRead` and `MultiWrite` connect the ordinary socket API to the pipe paths without intermediate buffers.

**Current limitation.** Guest `MSG_WAITALL` and out-of-band semantics are not implemented, ancillary messages are rejected, and the frontend does not generate `SIGPIPE` on `EPIPE`. Socket buffer-size options store hints but do not resize pipes. Datagram and sequenced-packet sockets are not supplied by this frontend. These compatibility gaps are recorded under [Vsock limits and host UAPI](open-questions.md#vsock-limits-and-host-uapi).

The safe backend and router compile into the endovisor’s Rust host library. Trusted C code implements Linux file operations and user copies. The [implementation status](implementation-status.md#foundation-and-the-memory-backed-disk) describes that build boundary; no Rust trait object crosses the image ABI.

<div class="background">

**Linux: endpoint files.** A file object retains endpoint state and file operations. A file descriptor is a process-local integer referring to that object. Opening a miscellaneous character device invokes its file operations. Accepting a connection reserves and installs a new descriptor in the calling task; a worker cannot install one into another task’s descriptor table.

</div>

Opening `/dev/klet-vsock` creates an unbound host endpoint at CID 2. The device defaults to mode 0600. `O_NONBLOCK` controls waiting; `O_CLOEXEC` closes the descriptor on execution of another program. The fixed-width layouts and ioctl encodings are in `endovisor/uapi/klet_vsock.h`: `klet_vsock_addr` contains two `u32` fields, `cid` and `port`; `klet_vsock_accept` adds flags and a signed descriptor result.

| Operation | Host contract |
|---|---|
| `KLET_VSOCK_BIND` | Bind a port; zero allocates an ephemeral port |
| `KLET_VSOCK_LISTEN` | Listen with a backlog from 1 through 128 |
| `KLET_VSOCK_ACCEPT` | Return a descriptor and peer; accepted flags permit `O_NONBLOCK` and `O_CLOEXEC` |
| `KLET_VSOCK_CONNECT` | Connect; return `EINPROGRESS` if nonblocking and pending |
| `KLET_VSOCK_SHUTDOWN` | Close receive, send, or both directions |
| `KLET_VSOCK_GETNAME` / `KLET_VSOCK_GETPEERNAME` | Query local or connected peer address |
| `read` / `write` / `poll` | Transfer an available prefix or observe readiness and terminal state |

An empty nonblocking accept yields `EAGAIN`. Unknown destination yields `EHOSTUNREACH`; refusal or full backlog yields `ECONNREFUSED`; peer reset yields `ECONNRESET`. Repeating host `CONNECT` queries the pending or completed result, without starting another attempt. A failed host endpoint must be closed and reopened to retry. The UAPI has no timeout-setting ioctl; blocking waits are signal-interruptible.

Accept copies the result to the caller before installing the reserved descriptor. Failure creating the file or copying that result resets the undelivered connection and releases its resources. Host notifier objects retain their Linux wait record through callbacks and file release. A host wake never depends on a guest worker.

Host reads drain published bytes to EOF after peer send shutdown. Writes after peer receive shutdown fail with `EPIPE` and send `SIGPIPE`; reset yields `ECONNRESET`. Closing a connected host file closes receive before send, as guest socket close does, preserving the rule that a peer observing EOF can no longer publish writes to the closed socket.

A guest `shutdown` closes the selected pipe roles directly. When the last reference to a guest connection drops, the guest closes receive before send and queues a `Shutdown(Both)` control message, whose handler in the router closes the roles in the same order.

The helper library and `klet-vsock-listen` and `klet-vsock-connect` programs wrap this device. A host server opens it, binds and listens; a guest connects to CID 2; the host accepts and uses ordinary read/write/poll. Unchanged host `AF_VSOCK` programs require the native VirtIO path or adaptation to this character-device UAPI.

## Data-path and waiting policy

A contiguous guest user-memory transfer uses `PIPE_COPY` to reserve, copy, and commit in one host call. Each call handles at most 1 MiB and stops at ring wrap. A guest send or receive tries at most two contiguous prefixes before returning available progress, which covers the whole ring. Peek uses one. If the copy stops at a user page that is not present, the guest resolves the fault and continues with the rest of the range, so an ordinary transfer is short only when the pipe is full or empty or a fault cannot be resolved. Vectored I/O uses reserve, VM-copy callbacks, and commit. [Byte pipes](byte-pipes.md#copying-to-and-from-application-memory) states the partial-fault and finalization rules.

The guest retains its connected object under the socket-state lock and releases that lock before copying. Separate transmit and receive mutexes permit full-duplex traffic. Host copies likewise hold only their direction mutex, with no pipe metadata or router lock spanning the copy. Each host file caches one strong `Connected` reference after connect or accept, or on its first connected poll/I/O after asynchronous establishment. Concurrent installers atomically publish one handle and release duplicate references. Established read, write, demand registration, readiness and reset call that handle directly; no router lookup, new allocation, or additional lock occurs on those paths. File release drops the reference after operations finish. Cold bind/listen/connect/accept and close remain serialized by the router mutex.

Ordinary pipe notifications are requested only after an attempt that found the pipe not ready, with one exception for polled sockets that is described below. Readers ask for one byte; blocked writers ask for the smaller of the write size and half capacity. Poll uses a one-byte threshold for an unready direction. Registration atomically samples readiness and arms delivery, so a peer’s earlier progress triggers an immediate event and later progress satisfies retained demand. Successful traffic with no demand raises no ordinary IRQ.

Asterinas’s `Pollee` registers pollers before sampling state and caches readiness. Local transfers invalidate the cache; IRQ notification invalidates it again. The connection callback uses two combined take/rearm calls, one for each role, and wakes matching observers directly. A ready level does not cause the callback to request another ordinary event.

Guest poll reports `IN` for data or receive terminal state, `RDHUP` for receive closure, `HUP` for both-direction closure, and `ERR | HUP` for reset. Guest `OUT` includes transmit terminal state so a write can return its error. Host poll reports the same events from the same pipe states, so a host writer that polls also learns that its write will fail. Events do not consume EOF or closure, so a later poller still observes them.

A socket that has been polled needs one more rule. An application that uses edge-triggered `epoll`, as the Tokio runtime does, may stop reading after a read that returns fewer bytes than it asked for, without ever seeing `EAGAIN`. No attempt found the pipe not ready, so by the rule above nothing would ask for the next notification, and later data would never wake the application. Each socket therefore remembers whether it has ever been polled: the guest sets the mark when a poll call registers a poller, and the host sets it on every poll callback. On such a socket, a read or write that makes only partial progress asks for the next one-byte notification before it returns, and so does a host `accept` on a polled listener. A socket that is never polled makes no extra request, so blocking streams keep their notification-free fast path.

Before a blocking call sleeps, each side adaptively retries for a bounded interval. The per-direction window starts at 4 microseconds, grows by 2 after success or a quick wake, and halves after unsuccessful spinning, down to zero. The default ceiling is 20 microseconds on both sides. Guest `typedio_vsock_spin=0`, exposed as `ASTER_VSOCK_SPIN=0`, disables it. Host module parameter `vsock_spin_us`, exposed as `ASTER_HOST_VSOCK_SPIN_US`, has a ceiling of 50 microseconds and also accepts zero.

Guest spinning yields to pending preemption and is skipped when tasks are queued or a same-CID peer shares the only vCPU. Host spinning stops for rescheduling or signals and requires preemption enabled. The reason to spin is that a peer running on another CPU often responds sooner than sleep and wakeup complete. With one guest vCPU and a separately running peer, spinning substantially increased measured 64-byte round trips per second while bulk throughput changed little. [Performance results](performance-results.md) gives the comparison and configuration.

Spinning spends CPU time when the peer is slow: up to the configured window before each sleep, with repeated waits able to spend more over a whole call. It offers no benefit while both sides share one CPU and only one can run. Nonblocking calls do not spin; after failure they request the next notification before returning `EAGAIN`.

After spinning, a guest caller registers its signal-aware waiter, installs pipe demand, and sleeps without holding a direction lock. The host snapshots its wait sequence before installing demand and sleeps only if publication has not changed that sequence. Both retry the operation after waking and return partial progress without waiting to fill the whole application buffer. These waiting rules avoid both lost wakeups and an interrupt for every message.
