# TypedIO Vsock

TypedIO Vsock multiplexes socket connections between communication contexts
over a single device attachment.
A **flow** is identified by its source and destination addresses,
each containing a context identifier (CID) and port.
The Asterinas frontend owns local port bindings, listeners, accept backlogs,
and socket state machines.
The safe Vsock backend routes control messages between contexts and creates
byte pipes for established flows.

## Addressing

Every vsock endpoint is identified by an `Address`: a CID and a port.

```rust
pub struct Address {
    pub cid: ContextId,
    pub port: Port,
}
```

A `ContextId` is a host-assigned numeric identifier.
Each vsock attachment has a configured CID; a kernelet with several
attachments uses the attachment whose CID matches the local address.

A `Port` is a 32-bit number that the local socket binds or selects.
Port allocation is local socket policy — not something vOSTD or the
host framework enforces.

## Flows and attempts

A connection between two endpoints is identified by a `Flow`:

```rust
pub struct Flow {
    pub source: Address,       // sender of a control message
    pub destination: Address,  // recipient
}
```

Every control message carries a flow and an `AttemptId`:

```rust
pub struct AttemptId(pub u64);
```

The initiator chooses an attempt ID that it never reuses for the same
address pair within an attachment generation.
The peer echoes the same attempt ID throughout the handshake.
This prevents a delayed message from a retired connection from changing
the state of a new connection to the same addresses.

The backend checks the current attempt and connection state.
A message with a stale attempt ID is rejected without allocating a new
flow record.

## Protocol types

The vsock protocol uses separate queues for sending control and receiving
events.
Sending never blocks on posted receive slots; receiving never exhausts
the send queue's credits.

**Requests.**
`VsockRequest` selects an operation:

```rust
pub enum VsockRequest {
    SendControl(VsockControlMessage),
    ReceiveEvent,
}
```

`SendControl` submits a control message for validation and routing.
`ReceiveEvent` posts a receive slot, completed when an incoming event
arrives.

**Replies.**
`VsockReply` reports the outcome:

```rust
pub enum VsockReply {
    ControlSent,
    Event(VsockEvent),
}
```

`ControlSent` means the backend accepted the control message —
not that a connection is established.

**Events.**
`VsockEvent` delivers an incoming control message or the endpoints of an
established connection:

```rust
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

**Control messages.**
`VsockControlMessage` carries a flow, an attempt, and a kind:

```rust
pub struct VsockControlMessage {
    pub flow: Flow,
    pub attempt: AttemptId,
    pub kind: VsockControlKind,
}

pub enum VsockControlKind {
    ConnectOffer,
    ConnectAccept,
    Shutdown(ShutdownDirection),
    Reset,
}
```

`ConnectOffer` proposes a connection to the destination's listener.
`ConnectAccept` admits the offer — the backend arranges pipes after this.
`Shutdown` announces that the sender is closing one or both directions.
`Reset` aborts the flow.

## Control delivery and connection setup

Incoming control messages must reach a frontend even when it has sent
no request for that flow.
The frontend keeps a bounded set of `ReceiveEvent` requests posted on a
receive queue.
The backend holds each posted request until an event is available,
then completes it with `VsockReply::Event(...)`.

The frontend's IRQ callback drains the receive queue and replenishes
receive slots.
A receive queue occupied by pending receives cannot consume the send
queue's credits — they are independent.

Connection setup proceeds in four steps:

1. **Offer.** The initiating frontend selects its local address, installs
   a connecting socket entry, and sends `ConnectOffer` with both addresses
   and a fresh attempt ID.
2. **Accept.** The backend validates the source CID and routes the offer to
   the destination context.
   The destination frontend looks up its local listener, reserves backlog
   space, and sends `ConnectAccept`.
   No application-level `accept` call is required for this handshake.
3. **Pipes.** On a valid `ConnectAccept`, the safe backend reserves two
   generic byte pipes from the framework — one for each direction — and
   publishes an `Established` event to each side with the appropriate
   `Producer` and `Consumer` roles.
   Pipe creation and endpoint transfer use common framework mechanisms;
   flow lookup and the establish/decline decision belong to the vsock backend.
4. **Local completion.** Each frontend associates the received endpoints
   with its socket entry.
   The initiator completes its local connect operation; the listener places
   the established socket on its accept queue.
   `accept()` dequeues that socket locally.

If pipe allocation fails, the backend rejects the attempt and releases
unpublished resources.
If a peer disappears after publication, the backend resets the surviving
side and closes the associated pipe directions.

## Shutdown and reset

`Shutdown` describes the sender's direction closure:

- `ShutdownDirection::Send`: the sender will produce no more bytes.
  The peer's consumer sees end-of-file after draining published data.
- `ShutdownDirection::Receive`: the sender will consume no more bytes.
  The peer's producer can still write, but no one reads.
- `ShutdownDirection::Both`: ends both production and consumption.

`Reset` aborts the flow immediately.
The backend applies these transitions through generic `PipeControl` methods.

## Frontend integration

Asterinas already separates local port, listener, and connection tables in
its vsock transport layer.
TypedIO integration introduces a transport beneath those socket state
machines that uses TypedIO queues and pipes instead of VirtIO virtqueues.

The frontend receive dispatcher routes events to the socket table:

```rust
match event {
    VsockEvent::Control(control) => sockets.on_control(control)?,
    VsockEvent::Established { flow, attempt, tx, rx } => {
        sockets.establish(flow.destination, flow.source, attempt, tx, rx)?;
    }
}
```

The established socket's send path uses `tx.try_reserve`, `produce`, and
`commit` to send data.
Its receive path uses the corresponding consumer operations to read.
The frontend preserves Asterinas's existing `MultiRead`/`MultiWrite` buffer
interfaces, partial-I/O rules, signal-aware waits, and `Pollee` readiness
notifications.

## Backend integration

The safe vsock backend implements `Backend<host::VsockRequest>`:

```rust
impl Backend<host::VsockRequest> for VsockBackend {
    fn handle(&self, request: HostRequest<host::VsockRequest>) {
        match request.message() {
            host::VsockRequest::SendControl(control) => {
                match self.route_control(request.caller(), *control) {
                    Ok(()) => request.finish(host::VsockReply::ControlSent),
                    Err(e) => request.finish_error(e),
                }
            }
            host::VsockRequest::ReceiveEvent => {
                self.receivers.enqueue(request)
            }
        }
    }
}
```

`route_control` validates the source CID against the caller's identity,
checks peer and port restrictions from the attachment, and executes the
handshake logic.
An unknown destination, a disallowed route, or an invalid state transition
is rejected without allocating an unbounded flow record.

`receivers.enqueue` holds the receive request until an event is available
for that frontend, then completes it.
It never blocks a host worker waiting for the kernelet.

The backend owns the mapping from flows to `PipeControl` handles.
After publishing `Established` events, the backend retains these handles
for shutdown and reset.
Stream payload never passes through the backend —
bytes travel directly through the assigned pipes.

## Data path and waiting

Established stream payload uses the byte-pipe path described in
[Byte pipes](../byte-pipes/):

```
Application → VmReader → Producer → pipe buffer → Consumer → VmWriter → Application
```

The frontend serializes access to each endpoint with a sleepable lock,
preserving Asterinas's signal-aware `SocketPrivate::block_on` and
`Pollable::wait_events` path.
Interest-gated IRQ delivery avoids waking the frontend when no socket
is waiting for the notification.

Busy polling remains an optional policy for evaluation.
The default path uses pipe transfers, interest-gated interrupts, and
task-level waits — parking only the calling task, not the vCPU.

## What's next

[TypedIO Block](block.md) covers the block protocol: read, write, flush,
sequencer ordering, and Linux BIO submission.
The [interface specification](../interface-spec/) gives the exact Rust
definitions for every vsock type, variant, and integration point.