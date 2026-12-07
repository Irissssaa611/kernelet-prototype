# Vsock Protocol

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

**Relationships.**
- Used as `discover::<VsockProtocol>()` to find vsock attachments.

---

## `VsockConfig`

```rust
#[derive(Message)]
pub struct VsockConfig {
    /// The context identifier assigned to this attachment.
    pub cid: ContextId,

    /// Maximum number of simultaneous flows.
    pub max_flows: u32,

    /// Per-pipe capacity in bytes.
    pub pipe_capacity: u32,

    /// Maximum depth of the control-send queue.
    pub send_queue_depth: u32,

    /// Maximum depth of the event-receive queue.
    pub recv_queue_depth: u32,
}
```

**Relationships.**
- Obtained through `Device::config()`.
- `cid` is the local address's context for this attachment.

---

## `VsockRequest`

```rust
/// An operation submitted to the vsock device.
/// Control sending and event receiving use separate queues
/// with independently reserved credits.
#[derive(Message)]
pub enum VsockRequest {
    /// Submits a control message for validation and routing.
    SendControl(VsockControlMessage),

    /// Posts one receive slot.  Completed when an incoming event
    /// is available.
    ReceiveEvent,
}
```

**Essential.** The send queue and receive queue are independent.
A receive queue full of pending `ReceiveEvent` slots cannot exhaust
the send queue's credits.

**Relationships.**
- `SendControl` is submitted on the control-send queue.
- `ReceiveEvent` is submitted on the event-receive queue.
- The backend may hold `ReceiveEvent` requests until an event arrives.

---

## `VsockReply`

```rust
#[derive(Message)]
pub enum VsockReply {
    /// The backend accepted the control message.
    /// Does not mean a connection is established.
    ControlSent,

    /// Delivers one incoming event and consumes the posted receive slot.
    Event(VsockEvent),
}
```

**Relationships.**
- `ControlSent` completes a `SendControl` request.
- `Event` completes a `ReceiveEvent` request.

---

## `VsockEvent`

```rust
#[derive(Message)]
pub enum VsockEvent {
    /// Delivers peer control to the recipient's socket state machine.
    Control(VsockControlMessage),

    /// Completes the handshake and transfers pipe endpoints.
    Established {
        /// The peer's address is `flow.source`; the local address
        /// is `flow.destination`.
        flow: Flow,

        /// Identifies the handshake that created these pipes.
        attempt: AttemptId,

        /// Produces bytes from the local destination toward the peer
        /// source.
        tx: Producer,

        /// Consumes bytes produced by the peer source for the local
        /// destination.
        rx: Consumer,
    },
}
```

**Essential.** An `Established` event transfers two pipe endpoints.
The `tx: Producer` sends bytes to the peer; the `rx: Consumer`
receives bytes from the peer.
Transfer is rejected if either endpoint has an outstanding reservation.

**Relationships.**
- The frontend associates `tx` and `rx` with the local socket entry.
- Stream payload thereafter travels directly through the byte pipes.

---

## `VsockControlMessage`

```rust
#[derive(Clone, Copy, Message)]
pub struct VsockControlMessage {
    /// Identifies this message's sender (`source`) and recipient
    /// (`destination`).
    pub flow: Flow,

    /// Distinguishes this handshake from earlier uses of the same
    /// address pair.
    pub attempt: AttemptId,

    /// The connection-state transition being communicated.
    pub kind: VsockControlKind,
}
```

**Relationships.**
- Carried in `VsockRequest::SendControl` and `VsockEvent::Control`.
- A reply from the peer reverses `flow.source` and `flow.destination`
  and echoes `attempt`.

---

## `VsockControlKind`

```rust
#[derive(Clone, Copy, Message)]
pub enum VsockControlKind {
    /// Proposes a connection to the destination's listener.
    ConnectOffer,

    /// Admits the peer's offer.  The backend arranges pipes after this.
    ConnectAccept,

    /// Announces permanent closure of one or both sender-side directions.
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
    /// The sender will produce no more bytes.
    Send,

    /// The sender will consume no more bytes from its peer.
    Receive,

    /// The sender ends both production and consumption.
    Both,
}
```

**Relationships.**
- `Send` fences new producer reservations; the peer's consumer sees
  end-of-file after draining.
- `Receive` informs the peer that further production cannot succeed.

---

## `Flow`

```rust
/// The ordered address pair identifying a connection.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Flow {
    /// The sender of a control message, or the peer of an
    /// `Established`-event recipient.
    pub source: Address,

    /// The recipient of the control message or established event.
    pub destination: Address,
}
```

**Relationships.**
- A peer's reply reverses `source` and `destination`.

---

## `Address`

```rust
/// A socket address within a communication context.
/// Identifies a socket but does not grant permission to access it.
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

**Essential.** A host-assigned numeric identifier for a communication
context.  Each vsock attachment has a configured CID.
The frontend selects attachments whose CID owns the local address.

---

## `Port`

```rust
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Port(pub u32);
```

**Essential.** The port number selected or bound by the local socket.
Port allocation is local policy — not enforced by vOSTD or the
host framework.

---

## `AttemptId`

```rust
/// Identifies one handshake and the connection established from it.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct AttemptId(pub u64);
```

**Essential.** The initiator chooses an attempt ID that it MUST NOT
reuse for the same address pair within an attachment generation.
The peer echoes the same attempt ID throughout the handshake.
Stale messages with a retired attempt ID are rejected.
The backend checks the current attempt against its flow records.

**Relationships.**
- Carried in every `VsockControlMessage`.
- Returned in `VsockEvent::Established`.

---

## Open design: pipe creation API

When the vsock backend accepts a connection, it must create two byte pipes
and deliver their endpoints to the communicating frontends.
The API through which the backend requests pipe creation from the host
framework is **not yet specified**.
The proposal states that the backend "requests their creation through the
host framework," but does not define the interface.

This API must provide:
- A way for the backend to request a pair of pipes with a given capacity.
- Return of `Producer`/`Consumer` endpoints and a `PipeControl` for each pipe.
- Atomic delivery: either both pipes are created and endpoints are
  transferred, or none are.