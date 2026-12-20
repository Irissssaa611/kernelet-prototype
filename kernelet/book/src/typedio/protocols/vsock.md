# Vsock Protocol

The [vsock driver](../drivers/vsock.md) uses TX to send control messages and RX
to receive events. A TX completion reports the router's decision. Only an
`Established` event on RX delivers the two data endpoints.

## Device configuration

```rust
/// Associates the vsock device's configuration, request, and reply types
/// with a TypedIO protocol.
pub struct VsockProtocol;

impl Protocol for VsockProtocol {
    type Config = VsockConfig;
    type Request = VsockRequest;
    type Reply = VsockReply;

    const ID: ProtocolId = VSOCK_PROTOCOL_ID;
}

/// Protocol identifier used to discover TypedIO-vsock devices.
pub const VSOCK_PROTOCOL_ID: ProtocolId = ProtocolId(2);
```

```rust
/// Host-provided configuration for a vsock device attachment.
///
/// Open QueueRole::Tx for control and QueueRole::Rx for posted receives.
/// The first offer admitted by the router wins for an unordered
/// address pair. Queue acceptance alone does not reserve a flow.
#[derive(Message)]
pub struct VsockConfig {
    /// Local CID assigned to this kernelet's device attachment.
    /// The host rejects `0`, `1`, `2`, and `VMADDR_CID_ANY` (`u32::MAX`)
    /// when it creates the attachment. Require a unique live CID and
    /// one attachment per instance for the first profile.
    pub cid: ContextId,

    /// Unique host-assigned high half of locally initiated attempt IDs.
    /// Reattachment gets a fresh epoch. Exhaustion prevents attachment.
    pub attempt_epoch: u32,

    /// Positive cap on pending and established flows together. Reserve
    /// a slot at both peers before acknowledging an offer.
    pub max_flows: u32,

    /// Positive per-pipe byte limit. Use the smaller peer limit in
    /// both directions. Never shrink a pipe silently on allocation failure.
    pub pipe_capacity: u32,

    /// Positive maximum request depth of the device's TX queue.
    pub send_queue_depth: u32,

    /// Enables SeqPacket only when both peers support it and the
    /// effective capacity is at least five. False for the stream profile.
    pub seqpacket: bool,

    /// Positive maximum request depth of the device's RX queue.
    pub recv_queue_depth: u32,
}
```

Each attachment shares one TX queue and one RX queue across its connections.
Both use empty feature masks. TX accepts only `SendControl` and RX accepts only
`ReceiveEvent`. The host checks the role assigned at open and rejects a mismatch
with `SubmitError::Rejected(request, RejectionReason::InvalidRole)`.

## Addressing and connection identity

```rust
/// A 32-bit vsock CID matching `sockaddr_vm.svm_cid` in application addresses.
///
/// `VMADDR_CID_ANY` (`u32::MAX`) matches any local CID when binding.
/// Device configuration and control message source and destination addresses
/// use concrete CIDs.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ContextId(pub u32);
```

```rust
/// A 32-bit vsock port, bound or allocated by the local socket layer.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Port(pub u32);

/// Identifies a communication endpoint by CID and port.
/// The backend checks access permissions.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Address {
    /// The communication context containing the endpoint.
    pub cid: ContextId,

    /// The port bound by the endpoint in that context.
    pub port: Port,
}

/// The ordered pair of addresses on a control message or endpoint delivery.
///
/// The peer reverses the two addresses when replying. The backend associates
/// both orders with the same connection.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Flow {
    /// The sender of the control message. For `Established`, this is the
    /// recipient's peer.
    pub source: Address,

    /// The recipient of the control message or `Established` event.
    pub destination: Address,
}

/// Identifies a handshake so that attempts using the same address pair
/// can be distinguished.
///
/// During the initiating attachment's lifetime, each attempt on an address
/// pair uses a distinct value. Replies and subsequent control messages for
/// that attempt carry the same value.
///
/// Use the initiating attachment epoch as the high 32 bits. Allocate the
/// low 32 bits from one in offer order and reattach before wrap. Echo the
/// ID in replies. Reject stale results before endpoint installation.
/// Numeric ordering supports local lookup only. It does not order deliveries.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Message)]
pub struct AttemptId(pub u64);
```

## Queue requests and completions

```rust
/// A vsock request submitted through `Queue<VsockProtocol>`.
#[derive(Message)]
pub enum VsockRequest {
    /// Submits a control message on TX.
    /// The backend completes it with `VsockReply::ControlSent` after
    /// validating and accepting the message.
    SendControl(VsockControlMessage),

    /// Posts a receive request on RX.
    /// The request uses an RX credit. The backend completes it when a
    /// control message or endpoints are ready for delivery.
    /// Repost after every RX pop while running, including error results.
    ReceiveEvent,
}
```

```rust
/// The value returned when a vsock queue request completes successfully.
#[derive(Message)]
pub enum VsockReply {
    /// Completes a TX `SendControl` request after the backend accepts it.
    /// For an offer or acceptance, an independent RX event reports
    /// the outcome. Reset needs no additional RX acknowledgement.
    ControlSent,

    /// TX reached the router but the control had no effect. Release
    /// any provisional listener reservation or fail the connecting socket.
    ControlRejected(ControlError),

    /// Completes an RX `ReceiveEvent` request and delivers an event.
    Event(VsockEvent),
}

/// Router decision on an accepted TX request.
#[derive(Clone, Copy, Message)]
pub enum ControlError {
    /// Unauthenticated source, forbidden route or unreachable destination.
    Unreachable,
    /// Address pair already active or bounded event or flow quota exhausted.
    Busy,
    /// Attempt ID reused, expired or inconsistent with this transition.
    Stale,
    /// Socket type unavailable for this pair of attachments.
    Unsupported,
}
```

## Control messages

```rust
/// A control message sent through the device message queues.
/// The frontend submits it with `SendControl`. The peer receives a forwarded
/// message through `VsockEvent::Control`.
/// The backend may also generate `Reset` when an endpoint needs to end a
/// handshake or clean up a connection.
#[derive(Clone, Copy, Message)]
pub struct VsockControlMessage {
    /// The source and destination addresses for this message.
    pub flow: Flow,

    /// The connection attempt. A reply carries the same value as the request.
    pub attempt: AttemptId,

    /// Starts, accepts, or terminates a connection attempt or connection.
    pub kind: VsockControlKind,
}

/// A control operation sent through the device message queues.
#[derive(Clone, Copy, Message)]
pub enum VsockControlKind {
    /// Requests a connection to a listener of the same socket type at
    /// the destination address.
    ConnectOffer {
        /// The initiating socket's type. The backend records this value
        /// for subsequent connection checks.
        socket_type: VsockSocketType,
    },

    /// Accepts the connection attempt and confirms that the listener has
    /// reserved one backlog slot.
    /// The addresses are reversed relative to `ConnectOffer`.
    ConnectAccept,

    /// Rejects or aborts a handshake, or resets an established connection.
    Reset,
}

/// The socket type the initiator selects for the connection.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub enum VsockSocketType {
    /// `SOCK_STREAM` transfers an ordered stream of bytes.
    Stream,

    /// `SOCK_SEQPACKET` transfers ordered messages and preserves
    /// message boundaries.
    SeqPacket,
}
```

## Data endpoint delivery

```rust
/// An event that the backend delivers using a receive request posted on RX.
///
/// Map refusal to ECONNREFUSED and local deadline expiry to ETIMEDOUT. An
/// established reset wakes both directions with ECONNRESET.
#[derive(Message)]
pub enum VsockEvent {
    /// Delivers a forwarded connection request or termination message
    /// to a local socket.
    Control(VsockControlMessage),

    /// Delivers the local read and write endpoints of an established connection.
    /// Both deliveries must be committed before either side can observe
    /// successful establishment.
    /// Accept only matching addresses, attempt and mode. Release both
    /// endpoints on a stale delivery. Install both before completing
    /// connect or placing the child on the listener’s accept queue.
    Established {
        /// `source` is the peer address. `destination` is the local address.
        flow: Flow,

        /// The attempt that established this connection.
        attempt: AttemptId,

        /// Data transfer rules for the socket type confirmed in the handshake.
        data_mode: VsockDataMode,

        /// The producer for the pipe the local endpoint writes and the peer reads.
        tx: Producer,

        /// The consumer for the pipe the peer writes and the local endpoint reads.
        rx: Consumer,
    },
}

/// How a connection organizes data on its two unidirectional pipes.
#[derive(Clone, Copy, Message)]
pub enum VsockDataMode {
    /// Transfer a byte stream. A read or write may transfer a partial result.
    Stream,

    /// Transfer complete messages. Store the message length, flags, and
    /// payload in the same pipe for this direction.
    ///
    /// Both limits are positive. The limit plus the record header must fit
    /// in the corresponding pipe.
    /// Encode a little-endian u32 with MSG_EOR in bit 31 and the positive
    /// payload length in bits 0 through 30. Capacity must be at least five.
    /// Limit each payload to min(capacity - 4, 0x7fffffff). Reserve and
    /// commit both spans together. Drop an incomplete claim on error.
    ///
    /// Match the local transmit limit to the peer receive limit. A zero-byte
    /// send returns zero without publishing. Oversize sends return `EMSGSIZE`.
    /// Use exact reservations. Poll for five bytes and register the full
    /// pending record size for a blocking sender. A temporary shortage
    /// returns `EAGAIN` for nonblocking sends.
    ///
    /// Validate the length and complete publication before copying. Reset
    /// on malformed records. A short receive skips the suffix and reports
    /// `MSG_TRUNC`. Input `MSG_TRUNC` requests the original length. Preserve
    /// the cursor on `MSG_PEEK` or a zero-length receive. Deliver `MSG_EOR`
    /// only when the sender set the bit. On copy fault drop the claim
    /// without consuming the record, including after a partial copy.
    SeqPacket {
        /// Maximum payload the local endpoint can send in one message, in bytes.
        tx_max_payload: u32,

        /// Maximum payload the local endpoint can receive in one message, in bytes.
        rx_max_payload: u32,
    },
}
```
