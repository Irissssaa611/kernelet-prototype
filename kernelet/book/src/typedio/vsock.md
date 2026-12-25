# TypedIO Vsock

## Overview

TypedIO Vsock multiplexes many socket connections over a device attachment. A **flow** is identified by its source and destination addresses, each containing a context identifier (CID) and port. The Asterinas frontend owns its local port bindings, listeners, accept backlogs, and socket state machines. The safe Vsock backend routes control messages between contexts and arranges generic byte pipes for established flows. vOSTD provides typed queues, resource transfer, byte pipes, and IRQ delivery; it does not interpret Vsock addresses or maintain socket tables.

<div class="background">

**VirtIO: Vsock flows.** VirtIO Vsock identifies traffic using `src_cid`, `src_port`, `dst_cid`, and `dst_port`. Connection establishment uses `REQUEST` and `RESPONSE`; `RST` rejects or resets a connection, and `SHUTDOWN` communicates direction closure. Binding a port, listening, and accepting are local socket operations rather than messages in that transport protocol. Payload packets and per-socket buffer credits carry the established stream. See [VirtIO 1.2, §5.10.6](https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html).

</div>

TypedIO follows this flow-addressed control model. Once a connection is established, its payload uses two byte pipes instead of packets carrying a repeated flow header. Port allocation and connection policy remain in the frontend and safe backend; generic storage retention remains in vOSTD and the host framework.

Consider endpoint A at `42:5000` connecting to a listener at B’s `7:8000`. B’s frontend admits the connection, and the backend obtains two pipes from the generic framework. Each endpoint receives a `Producer` for sending and a `Consumer` for receiving: A’s producer feeds B’s consumer, and B’s producer feeds A’s consumer.

*Successful connection setup. Both frontends have posted receive slots; transport-send acknowledgements are omitted.*

```mermaid
sequenceDiagram
    participant A as Endpoint A<br/>42:5000
    participant H as Vsock backend
    participant F as Generic pipe framework
    participant B as Endpoint B<br/>7:8000

    Note over B: Local listener is ready
    A->>H: ConnectOffer: 42:5000 to 7:8000
    H->>B: Deliver ConnectOffer
    Note over B: Check listener and reserve backlog space
    B->>H: ConnectAccept: 7:8000 to 42:5000
    H->>F: Reserve two pipes and delivery resources
    F-->>H: A-to-B: P_ab, C_ab<br/>B-to-A: P_ba, C_ba
    H-->>A: Established<br/>tx = P_ab, rx = C_ba
    H-->>B: Established<br/>tx = P_ba, rx = C_ab
    Note over A,B: Each side now owns a Producer and a Consumer
    A->>B: A-to-B pipe<br/>A.tx produces, B.rx consumes
    B->>A: B-to-A pipe<br/>B.tx produces, A.rx consumes
```

`P_ab` and `C_ab` are the A-to-B pipe’s producer and consumer; `P_ba` and `C_ba` form the reverse pipe. `Established` attaches these roles to the local sockets.

## Protocol types and addressing

`VsockConfig` supplies the attachment’s assigned CID and limits on flows, pipe capacity, and control queues. Each local socket selects or binds a port within that CID. One attachment can therefore carry, for example, both `(42:5000 → 7:8000)` and `(42:5001 → 7:8000)`. The destination listener distinguishes these connections by their full address pairs.

If an instance has several Vsock attachments, the frontend also selects the attachment whose configured CID owns the local address.

`VsockRequest` selects a device operation; `VsockControlKind` describes a peer handshake or state change.

*Proposed shared protocol types, known to both frontend and backend. Address and control types are ordinary exchangeable values; they require no Vsock-specific resource hooks in vOSTD.*

```rust
/// An operation submitted to the TypedIO Vsock device.
/// Sending control and receiving events use separate queues.
#[derive(Message)]
pub enum VsockRequest {
    /// Submits a control message for validation and routing to its peer.
    SendControl(
        /// The addressed message and connection attempt it concerns.
        VsockControlMessage,
    ),
    /// Posts one receive slot, completed when an incoming event is available.
    ReceiveEvent,
}

/// The successful result of a device operation; failures use the error path.
#[derive(Message)]
pub enum VsockReply {
    /// The backend accepted the control message; connection setup may be pending.
    ControlSent,
    /// Delivers one incoming event and consumes its posted receive slot.
    Event(
        /// The event to dispatch to the frontend’s local socket state.
        VsockEvent,
    ),
}

/// An incoming control message or the data endpoints of an established flow.
#[derive(Message)]
pub enum VsockEvent {
    /// Delivers peer control to the recipient’s socket state machine.
    Control(
        /// The message’s destination identifies the local socket.
        VsockControlMessage,
    ),
    /// Completes the handshake and transfers this side’s two pipe roles.
    Established {
        /// The source is the peer; the destination is this event’s recipient.
        flow: Flow,
        /// Identifies the handshake that created these pipes.
        attempt: AttemptId,
        /// Produces bytes from the local destination toward the peer source.
        tx: Producer,
        /// Consumes bytes produced by the peer source for the local destination.
        rx: Consumer,
    },
}

/// A control message exchanged between two socket addresses.
/// Its flow and attempt identify the connection whose state may change.
/// Stream payload travels through the established byte pipes.
#[derive(Clone, Copy, Message)]
pub struct VsockControlMessage {
    /// Identifies this message’s sender and recipient.
    pub flow: Flow,
    /// Distinguishes this handshake from earlier uses of the same address pair.
    pub attempt: AttemptId,
    /// Specifies the connection-state transition being communicated.
    pub kind: VsockControlKind,
}

/// The meaning of a control message, independent of queue submission.
#[derive(Clone, Copy, Message)]
pub enum VsockControlKind {
    /// Proposes a connection to the destination’s listener.
    ConnectOffer,
    /// Admits the peer’s offer; the backend must still establish the pipes.
    /// This is a protocol response, not the application’s `accept` operation.
    ConnectAccept,
    /// Announces permanent closure of one or both sender-side directions.
    Shutdown(
        /// The directions being closed, from the control sender’s perspective.
        ShutdownDirection,
    ),
    /// Rejects a pending offer or aborts an existing connection attempt.
    Reset,
}

/// Selects which directions the sender of a shutdown message is closing.
#[derive(Clone, Copy, Message)]
pub enum ShutdownDirection {
    /// The sender will produce no more bytes.
    Send,
    /// The sender will consume no more bytes from its peer.
    Receive,
    /// The sender ends both production and consumption.
    Both,
}

/// The ordered address pair carried by a control message or incoming event.
/// A peer’s response reverses the pair; socket lookup also uses `AttemptId`.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Flow {
    /// The sender of control, or the peer of an established-event recipient.
    pub source: Address,
    /// The recipient of the control message or established event.
    pub destination: Address,
}

/// A socket address within a host-assigned communication context.
/// Addresses identify sockets but do not grant permission to access them.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Address {
    /// The communication context containing the socket.
    pub cid: ContextId,
    /// The socket’s port within that context.
    pub port: Port,
}

/// Identifies a communication context assigned to a Vsock attachment or the host.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ContextId(
    /// The host-assigned numeric context identifier.
    pub u64,
);

/// Identifies a local socket binding within one communication context.
/// A connection is distinguished by both local and peer addresses.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Port(
    /// The port number selected or bound by the local socket implementation.
    pub u32,
);

/// Identifies one handshake and the connection established from it.
/// The initiator chooses it and peers echo it throughout the connection.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct AttemptId(
    /// A value never reused for this address pair within an attachment.
    pub u64,
);
```

`VsockProtocol` implements the common `Protocol` trait with `Config = VsockConfig`, `Request = VsockRequest`, and `Reply = VsockReply`. These definitions belong to the device protocol; vOSTD uses their generic `Message` implementations without interpreting their fields.

A reply from the peer reverses the control message’s source and destination and echoes its `AttemptId`. Each side indexes its connection state by `(local address, peer address, attempt)`.

Attempt IDs prevent delayed messages from changing a later connection. The initiator must not reuse an attempt ID for the same address pair within an attachment; stale messages cannot update a new attempt. The backend checks the current attempt and connection state, and the end of an attachment, when its kernelet stops, invalidates its routes. These rules belong to the safe Vsock drivers.

The backend obtains the sender’s attachment identity from `AcceptedRequest::caller`, verifies that the source CID belongs to it, and applies the attachment’s peer and port restrictions. A caller-supplied address is routing data, not authority. An unknown destination, disallowed route, or invalid state transition is rejected without allocating an unbounded flow record. Framework resource checks still apply independently when a message transfers pipe endpoints.

## Control delivery and connection setup

Incoming connection attempts must reach a frontend even when it has sent no request for that flow. The driver keeps a bounded set of `VsockRequest::ReceiveEvent` operations posted on a receive queue. The backend holds each accepted operation until an event is available, then completes it with `VsockReply::Event(event)`; the driver drains that queue through its IRQ callback and replenishes receive slots. This uses the common request/completion mechanism and never blocks a host worker waiting for the kernelet.

Control sends use a separate queue with independently reserved credits. Completing a send with `ControlSent` means that the backend accepted the control message; it does not mean that a connection is established. A receive queue occupied by pending receives cannot exhaust the send queue’s credits. Backend pending events, flow records, and pipe storage are bounded and charged; admission reserves space for terminal events so a new connection attempt cannot consume the resources needed to reset an existing flow.

Connection setup proceeds as follows:

1. The initiating frontend selects its local address, installs a connecting socket entry, and sends `ConnectOffer` with both addresses and a fresh attempt ID.
2. The backend validates the source and routes the request to the destination context. The destination frontend looks up its local listener and reserves backlog space. It sends `ConnectAccept` if the connection can be admitted, or `Reset` otherwise. No application-level `accept` call is required to process this handshake.
3. On a valid `ConnectAccept`, the safe backend reserves two generic byte pipes and event capacity for both peers. It publishes an `Established` event to each side, with the appropriate producer and consumer roles. Pipe creation and endpoint transfer use framework mechanisms; flow lookup and the decision to establish the connection belong to the Vsock backend.
4. Each frontend associates the received endpoints with its socket entry. The initiator completes its local connect operation; the listener places the established socket on its local accept queue. An application’s `accept` dequeues that socket locally.

Preparation publishes no pipe endpoints until both event deliveries have reserved storage. If allocation fails, the backend rejects the attempt and releases unpublished resources. If a peer disappears after publication, the backend resets the surviving side and closes the associated pipe directions; outstanding reservations retain their storage until access ends. Bounded timeouts can abandon protocol setup, but cannot override those storage lifetimes.

`Shutdown` describes the sender’s direction closure. Ending production fences new reservations and publication and exposes end-of-file after already-published bytes drain; ending consumption informs the peer that further production cannot succeed. `Reset` aborts the flow; the backend applies these transitions through generic pipe closure.

The backend rejects late messages for a retired attempt. It retains bounded retirement state until queued control and teardown work is resolved before permitting address-pair reuse.

## Frontend and backend integration

Asterinas already separates its local port, listener, and connection tables in the [Vsock transport state](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/src/net/socket/vsock/transport/space.rs). Its current implementation is tied to VirtIO and supports one Vsock device.

TypedIO integration introduces a transport beneath those socket state machines. TypedIO puts socket operations above vOSTD’s generic mechanisms. Supporting multiple device attachments additionally requires extending device selection. Multiple sockets on one attachment are part of the flow model from the outset.

*Proposed frontend receive dispatch. `sockets` is an Asterinas-side table; its helpers process control transitions or attach pipe endpoints to the identified local socket.*

```rust
match event {
    VsockEvent::Control(control) => sockets.on_control(control)?,
    VsockEvent::Established { flow, attempt, tx, rx } => {
        sockets.establish(
            flow.destination, flow.source, attempt, tx, rx,
        )?;
    }
}
```

The established socket’s send path uses `tx.try_reserve`, `produce`, and `commit`; its receive path uses the corresponding consumer operations. The frontend preserves the existing `MultiRead`/`MultiWrite` buffer interfaces, partial-I/O rules, and `Pollee` readiness notifications. Local connect and accept waiters are awakened by socket-state transitions, not by transport-send completion. See the existing [connected-stream layer](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/src/net/socket/vsock/stream/connected.rs).

*Proposed safe backend sketch. `route_control` implements the validation, routing, handshake, and bounded event publication above. `receivers.enqueue` uses the authenticated caller to select its incoming-event queue and retains the receive until it can complete with an event. Both helpers validate the queue’s configured send/receive role.*

```rust
impl Backend<VsockProtocol> for VsockBackend {
    fn handle(&self, request: AcceptedRequest<VsockProtocol>) {
        match request.message() {
            VsockRequest::SendControl(control) => {
                let result = self.route_control(request.caller(), *control);
                match result {
                    Ok(()) => request.finish(VsockReply::ControlSent),
                    Err(error) => request.finish_error(error),
                }
            }
            VsockRequest::ReceiveEvent => self.receivers.enqueue(request),
        }
    }
}
```

The backend’s route and flow tables remain ordinary safe Rust state above TypedIO’s generic resource and notification mechanisms.

<div class="background">

**Linux: files and descriptors.** A kernel file object holds an open file or endpoint’s state and operations. A file descriptor is an integer in a particular task’s descriptor table referring to that object. Creating a file on a worker does not install a descriptor in the application’s table.

</div>

For host applications, a host-local socket adapter owns the host context’s port bindings, listeners, and accept backlog and participates in the same flow protocol. A trusted Linux file adapter exposes accept/read/write/poll, installs descriptors in the calling task, and retains file and pipe resources across asynchronous work. Failure to expose an established connection to an application resets that flow and closes its pipe endpoints safely. This proposed interface preserves Vsock addressing and stream behavior but does not support unchanged host `AF_VSOCK` binaries.

The file adapter reports partial user-copy progress and commits only transferred prefixes; a faulting host copy may sleep while its reservation retains storage. A kernelet-to-host or kernelet-to-kernelet stream copies once from the sender’s application memory into a pipe and once from the pipe to the receiver’s memory, without an intermediate backend payload copy. The Vsock backend does not forward established stream payloads. **Zero-copy** here means eliminating a copy at that transport boundary, not eliminating application-memory copies.

## Data-path and waiting policy

The default Vsock path uses direct pipe transfers, interest-gated IRQ delivery, and task-level waits. Waiting inside a Linux carrier would stop unrelated kernelet tasks on that vCPU; the frontend instead parks only the calling task. Busy polling remains an optional policy to evaluate.

The Asterinas adapter uses `Pollee`, its readiness registration/cache object, and preserves [its contract](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/src/process/signal/poll.rs): register before checking, notify when readiness arrives, and invalidate cached readiness when it disappears. It exposes no subscriber-count API, so the initial adapter keeps poll interest enabled for exposed sockets, as in the common example. More precise tracking belongs above vOSTD and must account for subscription lifetimes, not just blocked callers.

The socket frontend keeps Asterinas’s signal-aware `SocketPrivate::block_on` / `Pollable::wait_events` path and timeout handling; a new wait queue would use the kernel’s `Pause` extension. Bare OSTD `WaitQueue::wait_until` is uninterruptible. Frontend guards balance demand on every return, honoring partial-I/O rules before reporting interruption.

The host file adapter keeps blocking waits separate from poll/epoll delivery. A *wait generation* counts blocking notifications and terminal changes. The adapter snapshots it before testing the condition, registers demand before unlocking, and waits only while the generation is unchanged.

The active file operation retains its endpoint through lock reacquisition and balances demand on every return. Independent poll delivery and terminal wakeups preserve progress across zero-byte cancellation and peer-death races. Linux wait queues and socket policy remain outside vOSTD.

A large application operation can transfer several available prefixes within a bounded byte/time budget, amortizing service and scheduling overhead. Each prefix is committed promptly, including partial progress before a fault or wait; the driver never waits to fill a batch before publishing a small write. Pipe capacity is negotiated and charged through `VsockConfig`, not fixed by the prototype's 64 KiB setting. Measure capacity, batching, and core placement together: larger buffers retain more memory and do not remove request/reply dependencies.
