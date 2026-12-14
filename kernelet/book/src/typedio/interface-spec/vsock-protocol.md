# Vsock protocol

This specification describes the TypedIO-vsock protocol draft.
Whether to retain `AttemptId` remains open.
See [TypedIO-vsock](../devices/vsock.md) for how two kernelets establish a connection.

## `VsockProtocol`

```rust
pub struct VsockProtocol;

impl Protocol for VsockProtocol {
    type Config = VsockConfig;
    type Request = VsockRequest;
    type Reply = VsockReply;
    const ID: ProtocolId = VSOCK_PROTOCOL_ID;
}

pub const VSOCK_PROTOCOL_ID: ProtocolId = ProtocolId(2);
```

`discover::<VsockProtocol>()` returns the vsock device attachments available to the current kernelet.

---

## `VsockConfig`

```rust
#[derive(Message)]
pub struct VsockConfig {
    /// The local CID assigned to this attachment.
    pub cid: ContextId,

    /// The maximum number of concurrent flows on this attachment.
    pub max_flows: u32,

    /// The byte capacity of each pipe.
    pub pipe_capacity: u32,

    /// The maximum depth of the control send queue.
    pub send_queue_depth: u32,

    /// The maximum depth of the event receive queue.
    pub recv_queue_depth: u32,
}
```

`Device::config()` returns this configuration.
Flows on the same attachment share its local CID and TX/RX queue pair.
Each flow is identified by the CID and port at each end.

The queue returned by `Device::open_queue()` specifies the actual granted depth.
The frontend posts receive slots on RX up to that depth.

---

## `VsockRequest`

```rust
/// An operation submitted to a vsock device.
/// Control sends and event receives use separate queues with independently
/// reserved credits.
#[derive(Message)]
pub enum VsockRequest {
    /// Submits a control message for validation and routing.
    SendControl(VsockControlMessage),

    /// Posts a receive slot that completes when an incoming event is available.
    ReceiveEvent,
}
```

Submit `SendControl` on the control send queue (TX) and `ReceiveEvent` on the event receive queue (RX).
The backend may hold a `ReceiveEvent` request until an event arrives.
Pending receive slots consume only RX credits, leaving TX capacity available for control sends.

---

## `VsockReply`

```rust
#[derive(Message)]
pub enum VsockReply {
    /// Acknowledges backend acceptance of a control message.
    ControlSent,

    /// Delivers an incoming event by completing a posted receive slot.
    Event(VsockEvent),
}
```

`ControlSent` completes a `SendControl` request. Establishment is reported separately through `Established`.
`Event` completes a `ReceiveEvent` request.

---

## `VsockEvent`

```rust
#[derive(Message)]
pub enum VsockEvent {
    /// Delivers a peer control message to the recipient's socket state machine.
    Control(VsockControlMessage),

    /// Completes the handshake and transfers the pipe endpoints.
    Established {
        /// The peer address is `flow.source` and the local address is
        /// `flow.destination`.
        flow: Flow,

        /// Identifies the handshake that created these pipes.
        attempt: AttemptId,

        /// Produces bytes from the local endpoint to the peer.
        tx: Producer,

        /// Consumes bytes produced by the peer for the local endpoint.
        rx: Consumer,
    },
}
```

An `Established` event transfers two pipe endpoints.
The local frontend uses `tx: Producer` to send bytes to the peer and `rx: Consumer` to receive bytes from it.
An outstanding reservation on either endpoint causes the transfer to be rejected.
The frontend associates `tx` and `rx` with the local socket table entry. Stream payload subsequently travels through the byte pipes.

---

## `VsockControlMessage`

```rust
#[derive(Clone, Copy, Message)]
pub struct VsockControlMessage {
    /// Identifies the sender (`source`) and recipient (`destination`) of this message.
    pub flow: Flow,

    /// Distinguishes this handshake from earlier uses of the same address pair.
    pub attempt: AttemptId,

    /// The connection state transition being communicated.
    pub kind: VsockControlKind,
}
```

Both `VsockRequest::SendControl` and `VsockEvent::Control` can carry this message.
A peer reply reverses `flow.source` and `flow.destination` and echoes `attempt`.

---

## `VsockControlKind`

```rust
#[derive(Clone, Copy, Message)]
pub enum VsockControlKind {
    /// Proposes a connection to the listener at the destination.
    ConnectOffer,

    /// Accepts the peer's offer so the backend can arrange the pipes.
    ConnectAccept,

    /// Announces permanent closure of one or both directions at the sender.
    Shutdown(ShutdownDirection),

    /// Rejects a pending offer or aborts an existing connection.
    Reset,
}
```

---

## `ShutdownDirection`

```rust
#[derive(Clone, Copy, Message)]
pub enum ShutdownDirection {
    /// The sender ends production of outgoing bytes.
    Send,

    /// The sender ends consumption of bytes from the peer.
    Receive,

    /// The sender ends both production and consumption.
    Both,
}
```

`Send` blocks new producer reservations. The peer's consumer sees EOF once the published data has drained.
`Receive` reports that the sender has closed its consuming direction. The peer uses that event to update the sending state of its socket.

---

## `Flow`

```rust
/// The ordered address pair for a control message or endpoint delivery.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Flow {
    /// The sender of a control message or the peer of the `Established` recipient.
    pub source: Address,

    /// The recipient of a control message or an `Established` event.
    pub destination: Address,
}
```

A reply reverses `source` and `destination`. Both address orders refer to the same connection.

---

## `Address`

```rust
/// The address of a socket within a communication context.
/// The attachment determines the caller's access rights.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Address {
    pub cid: ContextId,
    pub port: Port,
}
```

---

## `ContextId`

```rust
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ContextId(pub u64);
```

A CID identifies a communication context.
The host configures one local CID for each vsock attachment, and that CID remains stable for the lifetime of the attachment.
The frontend selects an attachment using the socket's local CID.

---

## `Port`

```rust
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Port(pub u32);
```

The local socket layer chooses or binds the port number.
Port allocation policy belongs to that layer.

---

## `AttemptId`

```rust
/// Identifies a handshake and the connection that it established.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct AttemptId(pub u64);
```

In the current draft, the initiator selects a distinct attempt ID for each handshake between a given address pair during the attachment's lifetime.
The peer echoes that ID during the handshake and in subsequent control messages.
The backend checks its flow records to verify the current attempt and rejects stale messages carrying a retired attempt ID.

Each `VsockControlMessage` carries the attempt ID, and `VsockEvent::Established` returns it.

---

## Framework interaction

After the listener accepts the offer, the backend asks the host framework to create two byte pipes with the requested capacity.
Each pipe provides a `Producer`, a `Consumer`, and a `PipeControl` that the backend retains.
Endpoints are delivered to kernelets through `Established`.

Pipe-pair creation and endpoint publication have an all-or-nothing contract.
Success requires both pipes and committed endpoint delivery to both sides.
A failure before publication cancels both deliveries and releases any provisional pipe resources.
The design chapter describes the proposed `create_pipe_pair()` operation. The creation interface and the mechanism for committing both deliveries remain open.
