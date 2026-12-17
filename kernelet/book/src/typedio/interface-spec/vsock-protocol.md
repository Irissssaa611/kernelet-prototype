# Vsock Protocol

This page declares the vsock protocol types shared by the frontend and the host backend, including `VsockConfig`, `VsockRequest`, and `VsockReply`. The proposed vsock protocol module defines these types.

Vsock uses the TypedIO framework's `Message` trait to declare exchangeable types and the `Protocol` trait to associate configuration, request, and reply types. It submits requests and receives completions through queues, and uses byte pipe endpoints to transfer application data. See [Message and Protocol](message-and-protocol.md), [Queue API](queue-api.md), and [Byte Pipes](byte-pipes.md) for the common interfaces. See the [TypedIO-vsock design](../devices/vsock.md) for connection setup and data transfer.

## Device configuration

### `VsockProtocol`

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

The frontend calls [`discover::<VsockProtocol>()`](device-discovery.md#discover) to find device attachments it is authorized to use. It reads the configuration with [`Device::config()`](device-discovery.md#deviceconfig). During discovery, the framework compares the [schema digests](message-and-protocol.md#schemadigest) of the configuration, request, and reply types. These digests include the types of nested fields.

### `VsockConfig`

```rust
/// Host-provided configuration for a vsock device attachment.
#[derive(Message)]
pub struct VsockConfig {
    /// Local CID assigned to this kernelet's device attachment.
    /// The host rejects `0`, `1`, `2`, and `VMADDR_CID_ANY` (`u32::MAX`)
    /// when it creates the attachment.
    pub cid: ContextId,

    /// Maximum number of connections this attachment may hold at once.
    pub max_flows: u32,

    /// Configured capacity of a unidirectional pipe, in bytes.
    /// The maximum message size depends on the actual pipe capacity
    /// allocated at connection setup.
    pub pipe_capacity: u32,

    /// Maximum request depth of the device's TX queue.
    pub send_queue_depth: u32,

    /// Maximum request depth of the device's RX queue.
    pub recv_queue_depth: u32,
}
```

Each device attachment has a pair of TX and RX message queues shared by its connections. The frontend opens the queues separately and uses the depth granted for each queue. The framework assigns the role when opening the queue. The host checks each request against the recorded role. TX accepts only `SendControl`, and RX accepts only `ReceiveEvent`. A request submitted on the wrong queue ends with an error before it reaches vsock protocol handling. See [Device Discovery](device-discovery.md#deviceopen_queue) for the common queue opening procedure.

## Addressing and connection identity

### `ContextId`

```rust
/// A 32-bit vsock CID matching `sockaddr_vm.svm_cid` in application addresses.
///
/// `VMADDR_CID_ANY` (`u32::MAX`) matches any local CID when binding.
/// Device configuration and control message source and destination addresses
/// use concrete CIDs.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct ContextId(pub u32);
```

The device attachment identity reported by [`HostRequest::caller()`](backend-api.md#hostrequestcaller) is authoritative. The backend requires the source CID declared in a `SendControl` message to match the CID configured for that attachment. It then checks the destination address to determine whether the peer exists and whether the sender may access that CID and port.

### `Port`

```rust
/// A 32-bit vsock port, bound or allocated by the local socket layer.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Port(pub u32);
```

### `Address`

```rust
/// Identifies a communication endpoint by CID and port.
/// The backend checks access permissions.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct Address {
    /// The communication context containing the endpoint.
    pub cid: ContextId,

    /// The port bound by the endpoint in that context.
    pub port: Port,
}
```

### `Flow`

```rust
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
```

### `AttemptId`

```rust
/// Identifies a handshake so that attempts using the same address pair
/// can be distinguished.
///
/// During the initiating attachment's lifetime, each attempt on an address
/// pair uses a distinct value. Replies and subsequent control messages for
/// that attempt carry the same value.
#[derive(Clone, Copy, PartialEq, Eq, Message)]
pub struct AttemptId(pub u64);
```

The frontend and backend validate replies, resets, and endpoint deliveries against the address pair and `AttemptId`, and reject attempts that have already ended. The framework tracks attachment generations to recognize stale device handles.

## Queue requests and completions

### `VsockRequest`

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
    ReceiveEvent,
}
```

The frontend submits both requests through [`Queue::try_submit(request, tag)`](queue-api.md#queuetry_submit). The frontend chooses the [`RequestTag`](queue-api.md#requesttag) for that request and retrieves the same value from `Completion.tag` when it calls [`Queue::try_pop_completion()`](queue-api.md#queuetry_pop_completion). It records the tag and its associated operation before submission because the completion may arrive before the submission call returns.

For example, A submits `SendControl(msg)` on TX with `RequestTag(42)`, where `msg` is a `VsockControlMessage` carrying `ConnectOffer`. After accepting it, the backend completes A's TX request with `ControlSent` and the original tag, `42`. The backend completes a `ReceiveEvent` that B posted earlier with `Event(Control(msg))`. B retrieves `msg` from its own RX queue and uses the destination address to check for a local listener. After connection establishment, A retrieves `Established` from its own RX queue. It uses the completion tag to identify the corresponding `ReceiveEvent` and the event's `AttemptId` to verify which connection attempt owns the pipe endpoints.

After retrieving a successful RX result, the frontend posts another receive request while the device remains available. If the peer has no available receive request, the backend may hold the pending message within its quota. The worker can continue serving other requests.

### `VsockReply`

```rust
/// The value returned when a vsock queue request completes successfully.
#[derive(Message)]
pub enum VsockReply {
    /// Completes a TX `SendControl` request after the backend accepts it.
    /// A later RX event reports the outcome of connection setup.
    ControlSent,

    /// Completes an RX `ReceiveEvent` request and delivers an event.
    Event(VsockEvent),
}
```

Both TX and RX use `Queue<VsockProtocol>`, so both queues use the `VsockReply` selected by `Protocol::Reply` for successful completions. TX submits `SendControl(msg)` and the backend acknowledges acceptance with `ControlSent`. RX posts `ReceiveEvent` and the backend returns `Event(event)`, which carries a concrete `VsockEvent` such as `Control(msg)` or `Established { … }`.

Failures can occur at three stages. If `try_submit()` rejects the request, the frontend handles the [`SubmitError`](queue-api.md#submiterrorr) and removes its provisional record for the submission. If an accepted request fails during processing, the frontend retrieves the error from `Completion.result`. If the handshake fails after a `ConnectOffer` receives `ControlSent`, the backend sends `Reset` on RX to each side that is still waiting or holds reserved resources. See [`Queue::cancel()`](queue-api.md#queuecancel) for canceling a queue request. The backend records handshake cancellation in the connection attempt's state.

## Control messages

### `VsockControlMessage`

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
```

### `VsockControlKind`

```rust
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
```

### `VsockSocketType`

```rust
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

The listening frontend returns `ConnectAccept` only when the local listener's socket type matches and a backlog slot is available. Before creating the pipes, the backend confirms that the attempt is still active and selects the `VsockDataMode` using the socket type recorded for the handshake.

## Data endpoint delivery

### `VsockEvent`

```rust
/// An event that the backend delivers using a receive request posted on RX.
#[derive(Message)]
pub enum VsockEvent {
    /// Delivers a forwarded connection request or termination message
    /// to a local socket.
    Control(VsockControlMessage),

    /// Delivers the local read and write endpoints of an established connection.
    /// Both deliveries must be committed before either side can observe
    /// successful establishment.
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
```

`Established` transfers ownership of `tx` and `rx` through the [TypedIO resource transfer mechanism](../protocol/transfer.md#what-crosses-the-boundary). The framework delivers only endpoints with no outstanding reservations. The receiving frontend checks the addresses, connection attempt, and `data_mode` before installing the endpoints in its local socket. The initiator then completes `connect()`, and the listening frontend adds the new connection to its accept queue. The receiving frontend releases both endpoints of a stale delivery.

### `VsockDataMode`

```rust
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
    SeqPacket {
        /// Maximum payload the local endpoint can send in one message, in bytes.
        tx_max_payload: u32,

        /// Maximum payload the local endpoint can receive in one message, in bytes.
        rx_max_payload: u32,
    },
}
```

For each direction, the sender's `tx_max_payload` equals the receiver's `rx_max_payload`. A `SOCK_SEQPACKET` writer commits only after writing the whole message. When a record wraps around the end of the ring, both spans belong to the same commit. A write failure or cancellation before commit discards the entire record. Sending more than the payload limit returns `EMSGSIZE`. If capacity is temporarily insufficient, a blocking send waits for enough space and a nonblocking send returns `EAGAIN`. A zero-length send returns 0 and adds no record to the pipe.

The reader validates that the payload length is positive, fits the limit for that direction, and that the full record has been committed. An ordinary receive consumes one message. If the destination buffer is too small, it copies the prefix that fits, discards the rest of that message, and reports `MSG_TRUNC` through `recvmsg()`. Passing `MSG_TRUNC` as an input flag returns the original payload length. `MSG_PEEK` leaves the read position unchanged, and a zero-length receive also leaves the data in place. A sender's `MSG_EOR` flag is delivered with its message. An invalid record resets the connection as a protocol error.

## Framework interaction

The host backend publishes both `Established` deliveries with [`HostRequest::<VsockProtocol>::try_finish_pair()`](backend-api.md#hostrequesttry_finish_pair). The call takes two pairs, each containing a pending RX request and its reply. The backend first verifies that the two requests came from the two peers in this handshake and both carry `ReceiveEvent`. The backend serializes publication with cancellation of this handshake.

Here `a_rx` and `b_rx` are both `HostRequest<VsockProtocol>`. Both replies are `host::VsockReply::Event(Established { … })` values carrying the same `AttemptId` and the pipe endpoints for their respective side. The `flow` delivered to A points from B to A, and the one delivered to B points from A to B.

```rust
let result = HostRequest::<VsockProtocol>::try_finish_pair(
    (a_rx, reply_for_a),
    (b_rx, reply_for_b),
);
```

`Ok(())` means both replies and endpoint transfers have been committed. The backend retains both `PipeControl` handles to manage the connection. `Err(error)` returns both requests and both replies, and neither side receives `Established`. The backend uses the returned reason to complete requests invalidated by removal or cancellation. It returns any valid `ReceiveEvent` to the pending receive list and releases undelivered endpoints and control handles. A peer that is still waiting on a valid attachment can receive `Reset` through a pending `ReceiveEvent` and use it to end the connection attempt or release a backlog slot.

| Stage or event | Interface contract |
|---|---|
| The listener replies with `ConnectAccept` | The backend rechecks that the handshake is active and asks the framework for two unidirectional pipes. Each frontend obtains its local `Producer` and `Consumer`. The backend retains a `PipeControl` for each pipe. |
| Preparing and committing `Established` | Take one already submitted RX receive request from each side. Publication, handshake cancellation, receive request cancellation, and device removal have a defined order. At commit, both device generations and both receive requests must still be valid. Both results must be written before either can be retrieved. Each frontend can install its endpoints at its own pace. |
| Connection setup fails, is canceled, or a device is removed before publication | Discard both staged deliveries and release the provisional resources. Return still-valid receive requests to the pending list and complete the others under the common queue rules. The initiator stops waiting and the listener releases its reserved backlog slot. A late acceptance or endpoint delivery cannot revive the old connection. |
| Cancellation or removal after publication | The backend handles the connection as established and resets both pipes. A frontend retrieving the completion checks that its local attempt is still valid and releases stale deliveries. |
| Local device attachment removal | The framework sets the persistent `QueueEvents::REMOVED` flag and notifies the frontend through the bound VIRQ. The frontend reads the flag through `Queue::take_events()`, stops new requests, ends socket waits for this attachment, drains remaining completions, releases stale endpoints, and unbinds the interrupt. The flag is independent of message queue capacity. Reattachment uses a new generation. |
| Normal half-close | Use the corresponding pipe's directional state and notifications. The receiver can read bytes or complete messages committed before the producer closed. It observes EOF after draining them. The reverse pipe can continue transferring data. |
| An established connection is reset | The backend resets both pipes, stops new reads and writes, and discards unread data. A frontend that already has endpoints must be able to recognize the reset from a terminal pipe event and end its waits, even when the message queues and data buffers are full. The framework reclaims storage after existing accesses end and access rights are revoked. |

See the [Queue API](queue-api.md) for common completion rules, [Queue events](../request-pipeline/irq-and-draining.md#event-flags-and-draining) for device removal, and [`PipeControl`](byte-pipes.md#pipecontrol) for pipe closure and reset.

**Interfaces to complete.** The common queue specification must define how queue roles are passed and validated. The pipe specification must define reservations and commits across ring wraparound, notifications for a particular amount of free space, and distinct events for reset and directional closure. The vsock specification must still define the record header encoding, how `AttemptId` is assigned and validated for simultaneous connection attempts and attachment replacement, and which socket errors correspond to reset events.
