# TypedIO Vsock

## Overview

TypedIO Vsock multiplexes stream sockets over a device attachment. An **address** contains a context identifier (CID) and port. A **flow** has two endpoint addresses; a **connection attempt** also has an initiator-chosen attempt ID. Control messages orient the addresses from sender to recipient, and both orientations refer to the same connection.

The Asterinas frontend owns local port bindings, listeners, accept backlogs, and socket state. The safe host backend routes control between CIDs and obtains two generic byte pipes for each established connection. The TypedIO core and vOSTD supply transfer, storage, and notification mechanisms; they do not interpret socket addresses.

The host context has CID 2. The holder assigns a kernelet’s CID through the proposed Vsock form of `KLET_ATTACH_DEVICE` before startup. It must be unique among live sandboxes and at least 3. A host routing table maps each live CID to its attachment or the host context. Established payload travels through pipes, with one application-to-pipe copy and one pipe-to-application copy, and no backend forwarding copy.

For example, A at `42:5000` offers a connection to B at `7:8000`. B checks its listener and backlog, then accepts the offer. The backend obtains pipes A-to-B and B-to-A. A receives the first pipe’s producer and the second pipe’s consumer; B receives the opposite endpoints. Only then does each frontend report connection establishment locally.

## Protocol types and addressing

*Proposed configuration fields. Counts are per attachment; pipe capacity is in bytes per direction. The backend constructor derives effective limits from host policy and the holder’s requested CID.*

```rust
#[derive(Message)]
pub struct VsockConfig {
    pub cid: u32,
    pub max_flows: u32,
    pub pipe_capacity: u32,
    pub max_control_queues: u32,
    pub max_control_queue_depth: u32,
}
```

An assigned CID must fit the existing Asterinas `u32` address field and must not equal the wildcard value `u32::MAX`. Zero flow or queue-depth limits cannot support this device. Pipe capacity must be a nonzero power of two. The initial frontend needs two control queues, with separate credits for sends and posted receives; `max_control_queues` must permit them. Queue opening independently validates the requested depth. Invalid attachment parameters must fail before the configuration is published.

Configuration does not yet define defaults, how peers with different pipe capacities choose each direction’s actual capacity, or which attachment pays for cross-instance pipes and retained terminal state. Those choices remain [open](open-questions.md#vsock-limits-and-host-uapi); the backend must resolve and charge them before publishing endpoints. Multiple sockets on one attachment are required. Multiple-attachment selection by wildcard-bound guest sockets also needs an explicit rule.

*Proposed shared protocol types. `Message` derives the checked fixed-layout transfer form. Pipe endpoints are the only resources in these messages.*

```rust
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ContextId(pub u32);
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Port(pub u32);
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct AttemptId(pub u64);

#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Address {
    pub cid: ContextId,
    pub port: Port,
}
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Flow {
    pub source: Address,
    pub destination: Address,
}
#[derive(Clone, Copy, Message)]
pub struct VsockControlMessage {
    pub flow: Flow,
    pub attempt: AttemptId,
    pub kind: VsockControlKind,
}
#[derive(Clone, Copy, Message)]
pub enum ShutdownDirection { Send, Receive, Both }
#[derive(Clone, Copy, Message)]
pub enum VsockControlKind {
    ConnectOffer,
    ConnectAccept,
    Shutdown(ShutdownDirection),
    Reset,
}
#[derive(Message)]
pub enum VsockRequest {
    SendControl(VsockControlMessage),
    ReceiveEvent,
}
#[derive(Message)]
pub enum VsockReply {
    ControlSent,
    Event(VsockEvent),
}
#[derive(Message)]
pub enum VsockEvent {
    Control(VsockControlMessage),
    Established {
        flow: Flow,
        attempt: AttemptId,
        tx: Producer,
        rx: Consumer,
    },
}
```

`VsockProtocol` uses `VsockConfig`, `VsockRequest`, and `VsockReply` as its associated types. In `Established`, `flow.source` is the peer and `flow.destination` is the recipient. `tx` sends from that recipient to its peer; `rx` receives the reverse direction. `ShutdownDirection` is always from the control sender’s perspective.

A reply reverses the addresses and echoes the attempt ID. Each frontend looks up `(local address, peer address, attempt)`. The backend must also include authenticated attachment identity when resolving a flow; CID reuse after death cannot revive an old connection. An initiator must not reuse an attempt ID for a still-observable attempt. The allocator, exhaustion behavior, retirement lifetime, and simultaneous-open policy are [not yet fixed](open-questions.md#vsock-connection-retirement).

`AcceptedRequest::caller` supplies the sender’s instance and attachment. The backend checks that the source CID belongs to that attachment and applies configured peer and port restrictions. Address fields supply routing data, not authority. Unknown destinations and invalid transitions must fail without allocating unbounded state. Wildcard CID and port handling belong to local bind/port allocation, not to routed messages; support for reserved CIDs and loopback remains to be specified rather than silently truncating or remapping addresses.

## Control delivery and connection setup

The frontend keeps a bounded set of `ReceiveEvent` requests posted on a receive queue. The backend holds them until events arrive and then completes each with one `Event`. The frontend’s serialized queue worker drains and replenishes them using the [IRQ handshake](interrupts.md). A held receive consumes a request credit but does not occupy a worker waiting for the guest.

Control sends use another queue, so posted receives cannot exhaust send credits. `ControlSent` acknowledges backend acceptance of a control message, not completion of connect or shutdown. The request variant identifies the operation; the common queue-open interface currently has no Vsock queue-role field. Any enforcement of exclusive send/receive queue roles requires an additional definition and must not be assumed by the backend.

The framework calls `handle` inline and in submission order per queue. The Vsock backend must serialize changes to each connection and publication of its events across the two peers’ queues. It must not publish a delayed `Established` that revives a reset attempt. No framework lock is held across the handler; backend state synchronization and bounded pending-event storage remain its responsibility.

Connection establishment follows four steps:

1. The initiator installs a connecting socket entry and sends `ConnectOffer` with a fresh attempt ID.
2. The recipient checks its listener and reserves backlog capacity. It sends `ConnectAccept`, or `Reset` if it refuses. The application need not already be blocked in `accept`.
3. The backend reserves two pipes and event capacity for both peers before publishing either side’s endpoints. A failure releases unpublished resources and must terminate both sides’ setup state; merely failing the accept-send request would strand the initiator.
4. Each frontend installs its received endpoints. The initiator completes connect; the listener queues a connected socket for the application’s later `accept`.

The following table states required outcomes. Exact wire error codes, duplicate-control policy, and failure notification after partial endpoint publication still require the [connection error contract](open-questions.md#vsock-connection-retirement).

| State and input | Required transition or error |
|---|---|
| Unbound or bound socket starts connect | Install a fresh attempt and enter connecting; report immediate routing failure locally |
| Listener receives offer | Reserve backlog space and accept, or send reset to refuse |
| Connecting/accepted attempt receives matching `Established` | Install both endpoints once; complete connect or enqueue for accept |
| No listener or full backlog | Refuse the attempt; wake the initiator with a connection failure |
| Pipe allocation or endpoint transfer fails | Release unpublished resources; terminate both setup states and close any published peer roles |
| Duplicate offer/accept or wrong attempt | Never allocate a second connection or replace live endpoints; exact reply remains to be specified |
| Listener closes or local connect is cancelled during setup | Retire the attempt and notify the peer; a late accept cannot establish it |
| Connected socket shuts down send | Close its producer; peer drains published bytes and then reads EOF |
| Connected socket shuts down receive | Close its consumer; peer can no longer publish bytes to it |
| Reset or peer detachment | Abort the connection, reset its pipes, and wake surviving waiters |
| Late event for a retired attempt | Discard it and close any transferred roles; do not revive socket state |

The backend retains each flow’s `PipeControl`s after transferring the data endpoints. `Backend::detached(caller)` runs once after that caller’s carriers stop; the backend removes its routes, resets peers, and releases held receives and flow state. Active reservations continue to retain storage until their access ends. `is_cancelled` exposes cancellation of held requests but supplies no immediate wakeup by itself. Queue closure while the instance remains alive, cancellation progress for a held receive, and serialization with detach require the [remaining lifecycle contract](open-questions.md#order-cancellation-and-death).

Pending events and terminal notifications are bounded and charged. Cleanup must not depend on a dead or indefinitely stalled frontend posting another receive. How reset supersedes queued events, when retirement records release their credits, and how both sides learn of a failed `Established` transfer remain open. If encoding an endpoint-bearing reply fails, `Completer::finish` publishes `RequestError::ReplyTransfer` in the reserved completion slot and drops that reply’s resources; it cannot return an error to the backend. The connection design must account for this one-sided failure.

## Frontend and backend integration

The current `../kernel/core/src/net/socket/vsock/mod.rs` retains address conversion for kernelet builds but excludes the VirtIO stream socket and transport. The `socket` syscall also excludes `AF_VSOCK` stream construction under that feature. Registering a device alone cannot enable guest sockets.

The proposed TypedIO frontend belongs in the Asterinas integration code and is included from the core socket code under the `kernelet` feature, following the existing integration pattern in `asterinas/agent_channels.rs`. It reuses the common Vsock address type and follows the Unix stream and native Vsock socket interfaces. Boot initialization discovers the attachment, validates configuration, opens the two queues, posts receives, binds IRQs, and starts their workers before enabling socket creation. The native build continues to select its VirtIO implementation.

The frontend must provide bind, listen, accept, connect, send/receive, shutdown, close, poll/epoll, `getsockname`, and `getpeername`. Blocking, nonblocking, partial-I/O, and signal behavior are part of this socket interface. The existing `MultiRead`/`MultiWrite` traits feed pipe transfers; local connect and accept waiters wake from socket-state transitions, not `ControlSent`.

The safe backend is compiled into the host half of TypedIO and linked into the C endovisor as a prebuilt Rust object. Trusted C shims provide Linux file operations and user copies. The [implementation plan](implementation-plan.md#foundation-and-the-memory-backed-disk) specifies this build and ownership boundary; a Rust trait object does not cross the image ABI.

<div class="background">

**Linux: endpoint files.** A file object owns an open endpoint’s state and operations. A file descriptor is an integer in a task’s descriptor table referring to that object. A miscellaneous character device supplies file operations through a named device node. Creating a connection on a worker does not install a descriptor in the application’s table; installation belongs to the calling task.

</div>

Host applications open the proposed character device `/dev/klet-vsock`. `O_NONBLOCK` requests operations that do not wait for readiness; `O_CLOEXEC` closes the descriptor when the application executes another program. Each open creates an unbound endpoint in CID 2. A trusted file adapter owns host bindings, listeners, accept queues, and connected pipe endpoints. A small host helper library and tool wrap this interface; unchanged host `AF_VSOCK` binaries are not supported.

| Operation | Host application contract |
|---|---|
| `open` | Create an unbound endpoint; honor `O_NONBLOCK` and `O_CLOEXEC` |
| `BIND {port}` | Bind the endpoint to a host-context port; reject conflicting bindings |
| `LISTEN {backlog}` | Turn a bound endpoint into a listener with a bounded accept backlog |
| `ACCEPT` | Return a new connected descriptor and peer address; block or report `EAGAIN` when empty |
| `CONNECT {cid, port}` | Start a connection and report its final state through blocking or nonblocking semantics |
| `SHUTDOWN {how}` | Close send, receive, or both directions |
| `GETNAME` | Return the selected local or peer address; peer queries require a connection |
| `read` / `write` | Transfer a prefix through connected pipes; honor faults, EOF, reset, and nonblocking mode |
| `poll` | Register host waiters and report current readiness and terminal state |
| `close` | Release the endpoint and initiate the corresponding connection cleanup |

The UAPI must use fixed-width CID/port fields and define ioctl numbers, accepted flags, `GETNAME` selection, accepted-descriptor flags, and error codes before applications compile against it. Device-node access and any privileged-port or cross-sandbox restrictions must be enforced by the host. These details remain [open](open-questions.md#vsock-limits-and-host-uapi). Descriptor allocation, peer-address copy, and installation failure must leave no invisible live connection: release the new endpoint and reset its flow when it cannot be delivered to the caller.

A complete host-server/guest-client sequence is:

1. The holder creates a sandbox, attaches Vsock CID 3, and starts it.
2. The server opens `/dev/klet-vsock`, binds port 8000, and calls `LISTEN` with a bounded backlog.
3. A guest application creates an `AF_VSOCK` stream socket and connects to CID 2, port 8000. The guest frontend selects a local port and sends its offer.
4. The host endpoint adapter admits the offer against the listener backlog. The backend creates the two pipes and delivers their endpoints to the host adapter and guest frontend. Guest connect completes.
5. The server’s `ACCEPT` returns a connected descriptor and the guest’s CID/port. Server `read` receives guest writes; server `write` feeds guest reads. Either side may use poll instead of blocking.
6. Guest send shutdown closes its producer. The server drains remaining bytes and observes EOF, finishes its reply, and shuts down or closes its endpoint. Both sides release their sockets and pipe roles.

Host pipe endpoints subscribe through a host notifier callback that wakes Linux wait queues. Notification and file release must synchronize so a callback cannot use freed endpoint state. Host applications do not wait for a guest IRQ worker to learn that their pipe is ready.

## Data-path and waiting policy

The guest send path reserves its producer, copies an available prefix, and commits it. Receive uses the corresponding consumer operations. Each guest-side prefix requires reserve and commit services, plus any tenant-memory access services needed by vOSTD. A bounded multi-prefix loop amortizes syscall and scheduling costs; it does not remove those per-prefix service calls. Combined fast paths are an optimization only if measurements justify them.

The frontend retains the connected object under the socket-state lock and releases that lock before copying. Independent transmit and receive serialization permits full-duplex traffic. It must not copy the native Vsock implementation’s practice of holding one socket-state mutex throughout both send and receive; that would serialize the two directions. Shutdown must use a documented lock order and must not wait while holding the state lock.

Asterinas’s `Pollee` registers pollers before checking readiness and caches the result. The TypedIO adapter uses the pipe’s side-effect-free snapshot, invalidates cached state when readiness can disappear, and notifies when it appears. Initially, ordinary pipe interest stays enabled for sockets exposed to polling because the current polling interface supplies no subscriber-count API. Terminal state remains observable even after its event is consumed.

Guest blocking operations park only the calling guest task, using Asterinas’s signal-aware socket waits and timeout handling. They release endpoint locks before waiting, register demand before the final condition check, and honor partial progress before reporting an interruption. Parking a Linux carrier for guest socket readiness would stop unrelated guest tasks on that vCPU.

The host adapter uses Linux’s register–check–sleep pattern: retain the endpoint, register a waiter and interest, recheck a locked readiness snapshot, and sleep only if the operation still cannot proceed. A signal, timeout, close, or reset causes another check and balanced waiter removal. Nonblocking operations return the available prefix or `EAGAIN`; successful partial progress takes precedence over waiting for more bytes. Payload copies hold no pipe metadata lock.

Measure steady streaming separately from request/reply latency. Count two application-memory copies per delivered byte, guest reserve/commit calls per contiguous prefix, notification attempts, delivered IRQs, host wakes, worker runs, and unsuccessful retries. Pipe capacity, batching, contention, and shared-line callback fan-out can change those costs without changing the payload-copy count.
