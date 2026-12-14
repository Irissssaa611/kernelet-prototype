# TypedIO-vsock

TypedIO-vsock carries bidirectional byte streams between applications in two kernelets on the same Linux host.
The host framework and backend authorize access, route control messages, establish connections, and manage resources.
The applications exchange bytes through pipe endpoints held by the two kernelets.
The [Vsock protocol specification](../interface-spec/vsock-protocol.md) defines the proposed message types.

## 1. Design overview

**Each vsock attachment has one local CID and one device-level TX/RX queue pair.**
The host grants a kernelet access to the device through an attachment and configures its CID, permitted peers, and resource quotas.
All socket connections, or flows, using that CID share the queue pair and may connect to different peers.
The local and peer `(CID, port)` pairs identify a connection.
A kernelet with multiple local CIDs uses the attachment associated with each CID.

**Control messages use queues, and stream data uses byte pipes.**
A and B each have a device-level TX/RX pair. The directions are relative to each frontend.
A submits `SendControl` on its TX queue, and the host backend can deliver that message on B's RX queue.
B's replies travel through B's TX and A's RX.
Each frontend posts `ReceiveEvent` requests in advance, and each attachment reserves TX and RX credits independently.
An established flow has two independent unidirectional byte pipes.
For A→B, A holds the `Producer` and B holds the `Consumer` for the same framework-managed buffer.
The B→A pipe reverses those roles and has its own buffer and read and write positions.

**The listener agrees to the connection before either frontend installs its endpoints.**
A submits `ConnectOffer`. B's frontend finds a listener, reserves a backlog slot, and replies with `ConnectAccept`.
B's application can call `accept()` later.
The backend then asks the framework to create two pipes and arranges `Established` delivery on both RX queues.
Once the frontends install their endpoints, A completes `connect()` and B puts the established connection in its accept queue.
`ControlSent` acknowledges that the backend accepted a control message.
`Established` delivers the data endpoints.
If the listener declines or pipe creation or delivery preparation fails, the backend ends the attempt with `Reset`.
The listener releases any backlog slot it reserved for the attempt.

**Pipe capacity provides flow control.**
The sender reserves space, copies bytes into the buffer, and publishes them with `commit()`.
The receiver reserves published bytes, copies them out, and returns the space with `commit()`.
A full or temporarily empty pipe can cause an I/O call to return partial progress.
If no bytes were transferred, a nonblocking call returns `EAGAIN`, and a blocking call waits for readiness and retries.
The framework delivers pipe events to the frontend through a virtual interrupt (VIRQ), and the frontend wakes local tasks.

**Each direction can close independently.**
When A calls `shutdown(SHUT_WR)`, the backend closes the producer for A→B.
B sees EOF after it reads the remaining published bytes and can still send a response through B→A.
A reset aborts both pipes and discards unconsumed data. The backend then notifies the peer so its waiters can exit.

TypedIO-vsock reuses Asterinas socket addressing, port binding, listening, connection state, and task waiting.

| Mechanism | VirtIO-vsock | TypedIO-vsock |
|---|---|---|
| Control and data | The device's TX/RX virtqueues carry both control and data packets. | TX/RX carry control messages and connection events. Two byte pipes per flow carry stream data. |
| Connection completion | The initiator completes the connection on receipt of `RESPONSE`. | After the listener agrees, both frontends install the endpoints arranged by the backend. |
| Flow control | Peers exchange receive-buffer credit information. | Pipe reservations and consumer commits manage available space. |

The current design covers stream communication between kernelets.
Future work will adapt VirtIO to kernelets so the two transports can be measured separately in the same kernelet environment.
Section 7 describes an additional scenario in which a Linux userspace application connects through native `AF_VSOCK`.

## 2. Asterinas frontend

The frontend maps Asterinas socket operations onto TypedIO and manages local ports, listeners, connection state, and task waiting.
It opens and closes connections through the control queues and reads and writes established streams directly through the pipe endpoints.

### 2.1 Device state by local CID

The frontend discovers devices with `discover::<VsockProtocol>()`.
For each attachment it tracks the device handle, local CID, TX/RX queues, IRQ bindings, granted queue depths, and RX slot state.
A socket selects the attachment for its local address and uses that queue pair for subsequent control messages.
Removing an attachment invalidates its device state while the other local CIDs remain usable.

The frontend can reuse the port and listener organization in `VsockSpace`, `PortTable`, and `ListenerInner`.
In a shared listener table, the lookup key includes the local CID and port.
The attachment that receives an incoming `ConnectOffer` identifies the local CID for the listener lookup.
The frontend uses the full local and peer addresses to look up an existing connection.
The current protocol draft also carries an `AttemptId` to distinguish repeated connections between the same addresses. Section 8 describes the open decision.

The proposed `VsockTransport` abstraction connects control submission and incoming event processing to the socket state machine.
The TypedIO implementation uses `Queue<VsockProtocol>`. Each established connection holds its own `Producer` and `Consumer`.
The existing VirtIO implementation continues to handle `REQUEST`, `RESPONSE`, packet queues, and credits.
Both transports share the socket state for binding, listening, connecting, and waiting. Each interprets events according to its own protocol.

### 2.2 Control submission and incoming events

| Path | Frontend action | Completion handling |
|---|---|---|
| TX | Set up local state and register a request tag, then submit `SendControl` with `Queue::try_submit()`. | `ControlSent` records backend acceptance. An error completion identifies the original operation by its tag, so the frontend can handle the connection or control-send failure. |
| RX | Post `ReceiveEvent` requests up to the granted depth during initialization and replenish a slot after consuming its completion. | Dispatch `Control` or `Established` by attachment and by local and peer address. Verify that the event belongs to the current connection or attempt. |

A completion may arrive before the submission call returns, so the frontend registers the request tag first.
If submission fails immediately, the frontend rolls back the local state it reserved.
An accepted submission can still receive an error completion, which requires its own rollback.
For example, rejection of `ConnectOffer` ends the initiator's `Connecting` state and wakes `connect()`, while failure of `ConnectAccept` releases the listener's backlog slot.
The frontend cleans up each local record once if a completion and a terminal event arrive concurrently.

On receipt of a valid `ConnectOffer`, the listening frontend finds the listener and reserves a backlog slot before replying with `ConnectAccept`.
On receipt of `Established`, it installs the endpoints and converts the reservation into a child connection that the application can dequeue with `accept()`.
The initiating socket moves from `Connecting` to `Connected` after installing its endpoints.
Failure, reset, or timeout releases the local reservation and wakes the relevant tasks.

The IRQ handler or bottom half drains queues, updates connection state, and wakes waiters.
Work that sleeps, allocates, or copies user data runs in an appropriate task context.
A successful local `shutdown()` closes the corresponding socket direction. The backend applies the matching pipe operation and delivers the shutdown event to the peer.
If TX is temporarily full when the frontend tries to send a terminal control message, the frontend retries when a slot becomes available, subject to the connection or shutdown timeout.
The frontend may discard stale control messages and a `Reset` with no matching connection.
For a stale `Established`, it returns or releases the endpoints and arranges for the backend to retire the old attempt.

### 2.3 Data transfer and waiting

`send()` calls `try_reserve(limit)` on the `Producer`, copies application bytes with `produce()`, and publishes them with `commit()`.
The receive path calls `try_reserve()`, `consume()`, and `commit()` on the consumer side.
Each reservation covers at most one contiguous range. A transfer that wraps around the ring uses a second reservation.
If copying fails partway through, the frontend commits the successfully transferred prefix.
If a subsequent reservation returns `WouldBlock`, the frontend returns the byte count already committed.

When space or data is temporarily unavailable and the call makes no progress, a nonblocking call returns `EAGAIN`.
A blocking call reuses `block_on()` and `wait_events()`. It registers the waiter, checks readiness, and waits and retries as needed.
On a pipe event, the frontend updates readiness and wakes local tasks through `Pollee`.
The awakened task attempts a reservation to determine whether it can make progress.
Once the producer has closed and the pipe has drained, the consumer reservation reports EOF and `recv()` returns zero.
A reset sets a connection error and wakes waiters.

The control path holds table and connection locks briefly while updating state.
The data path copies user data outside those locks and uses each pipe endpoint exclusively.
An active reservation holds the endpoint borrow and must be committed or canceled before the caller blocks.
The frontend serializes I/O, event processing, and release of the same endpoint.

## 3. Framework design

vOSTD and the host framework provide device capabilities, queues, byte pipes, and notifications.
The host framework validates access against caller records, retains in-flight resources, accounts for quotas, and tears down instances.
The vsock backend interprets CIDs, port permissions, and the handshake.

### 3.1 Device discovery, queues, and credits

Each attachment opens TX and RX separately.
The framework reserves capacity independently for each queue, so outstanding RX receive slots cannot consume TX credits.
Accepting a request also reserves capacity for its completion.
The frontend posts RX requests up to the depth granted by `Device::open_queue()`.
If replenishment fails temporarily, the frontend retries when the queue recovers or on a later processing pass.
The common interfaces are defined in [Device discovery](../interface-spec/device-discovery.md) and [Queue API](../interface-spec/queue-api.md).

Queue completion, cancellation, and removal follow the framework contracts.
Every accepted request has one terminal completion.
Once cancellation is recorded and host access ends, the framework still completes the request. A live frontend continues draining those completions.
Detaching an attachment invalidates its device and queue handles for future submissions and keeps old completions separate from any new attachment.
If the instance has already stopped, the framework finishes reclamation on the host.

### 3.2 Pipe creation, endpoint delivery, and quotas

After the listener agrees, the backend asks the framework to create two unidirectional pipes of fixed capacity.
The proposed `create_pipe_pair()` operation returns four data endpoints and two `PipeControl` handles, or fails and releases any provisionally held resources.
The buffers can come from a common memory pool. Each pipe has its own storage range, read and write positions, and closure state.
Each frontend receives the producer for its outgoing pipe and the consumer for its incoming pipe.
The backend retains both control handles.

Before publishing a connection, the framework prepares `Established` delivery capacity on both RX queues.
The publication contract covers attachment detachment after capacity is reserved.
**When either frontend can observe successful establishment, the other endpoint delivery must already be committed.**
The frontends can then install their endpoints in their own contexts.
A failure before publication cancels both deliveries and releases provisional resources.
The interface for committing both deliveries and its synchronization with detachment remain open.

The framework bounds queue slots and pipe resources by attachment and accounts for aggregate usage per instance and across the host.
The backend maintains bounded flow, handshake, pending-event, and retirement records.
Admission for a new connection accounts for capacity to deliver setup failures and subsequent terminal events.
Pipe buffers are charged by the amount allocated. The framework waits for all relevant access to end before reusing the storage.

### 3.3 Pipe readiness, interrupts, and lifetime

The framework records queue completions as pending events and signals the frontend through the bound VIRQ.
Pipe readiness follows the same delivery pattern.
The frontend declares interest in `SPACE_AVAILABLE` or `DATA_AVAILABLE`.
A commit records a readiness event when an interested condition changes from false to true.
When the frontend enables interest, the framework checks current readiness under the same lock and immediately records any qualifying condition.
A reservation on its own leaves the notification state unchanged. Closure and errors are handled as terminal events.

After draining events, the frontend calls `rearm_irq()`.
Under the lock, the framework checks for pending events before re-enabling delivery.
If an event is still pending, `rearm_irq()` returns `false` and the frontend continues processing.
A return of `true` means that subsequent events can trigger another interrupt.
Asterinas wakes application tasks through `Pollee`.
The pipe interfaces are defined in [Byte pipes](../interface-spec/byte-pipes.md).

`PipeControl::close_producer()` closes the producer of one pipe.
It rejects new write reservations and subsequent publication. The consumer sees EOF once all published data has drained.
`PipeControl::reset()` aborts one pipe and discards its queued data.
Resetting a socket connection requires a reset on each of its two pipes.
A logical close or reset can take effect before in-flight access ends. The framework retains the underlying storage for the duration of that access.

When an instance dies, the framework stops its execution, revokes notification and cross-boundary access, and reclaims resources using its retention records.
Endpoint delivery uses the common `Message` resource-transfer mechanism.
An active reservation must end before the endpoint can transfer. The right to use the endpoint passes to the recipient on transfer.

## 4. Host vsock backend

The backend tracks attachment CIDs and access policies, handshake and connection records, pending events by destination, and connections whose resources are still being retired.
It routes control messages and manages handshakes and closure.
The frontends transfer application bytes through their pipe endpoints.

### 4.1 Routing and connection identity

The backend uses `HostRequest::caller` to identify the kernelet that submitted a control request.
It checks that the source attachment is valid and that the message's source CID matches the attachment's configured CID.
It looks up the destination attachment by CID, checks peer and port policy, and validates the connection state and attempt.
CIDs and ports identify the route. The attachment authorizes the caller to use the vsock device.
The destination frontend looks up the listener by local address.

A connection record contains both complete addresses, their endpoint identities, and the current state.
The backend looks up the same connection record for either address order and uses the message's source and destination to determine the sender and pipe direction.
An A→B `ConnectOffer` and a B→A `ConnectAccept` therefore refer to the same handshake.
The draft uses `AttemptId` to distinguish connection attempts between the same addresses.
Either design must prevent events from old queues or unfinished attempts from changing a later connection.

### 4.2 Handshake and event delivery

| State | Trigger | Backend action |
|---|---|---|
| `Offered` | A `ConnectOffer` passes validation. | Create a bounded attempt record and deliver the offer to the destination. |
| `Accepted` | The listener reserves a backlog slot and replies with `ConnectAccept`. | Validate the reply against the attempt and ask the framework to create the pipes and prepare delivery to both sides. |
| `Established` | Both deliveries have been committed. | Retain two `PipeControl` handles for directional shutdown and reset. |
| Failure | The listener declines, pipe creation or delivery preparation fails, or the attempt is canceled or times out. | Release unpublished resources, end the initiator's wait, and notify a listener that reserved a backlog slot. |

The backend validates `ConnectAccept` against its pending handshake records before asking the framework to allocate pipes.
A reply that arrives after cancellation or timeout is rejected without creating pipes.
The host framework belongs to the trusted computing base (TCB) for memory safety.
Keeping device-specific handshake policy in the safe backend lets new devices reuse the same trusted framework code.

The backend delivers an incoming event by completing a posted `ReceiveEvent` on the target kernelet's RX queue.
When no RX slot is available, the event waits in a bounded pending queue while the backend worker can process other work.
Reserved capacity lets admitted connections deliver terminal events even if later requests exhaust ordinary capacity.
A failure on a valid attempt is reported through a terminal protocol event. A control request that fails validation receives an error completion that the frontend matches to its original tag.
A terminal event changes state only when it belongs to the current attempt.

Pipe creation and delivery preparation may sleep and run on a worker.
The flow-table lock protects record operations. The backend releases it before calls into the framework or event delivery.
After such an operation, the backend rechecks the attempt so a timeout or detachment cannot revive it as `Established`.

### 4.3 Directional shutdown, reset, and teardown

| Operation | Pipe action | Result |
|---|---|---|
| `Shutdown(Send)` | Call `close_producer()` on the sender's outgoing pipe. | The peer sees EOF after draining the published bytes. The reverse direction remains usable. |
| `Shutdown(Receive)` | Call `close_consumer()` on the sender's incoming pipe. | The local endpoint stops consuming, and the peer socket updates its sending state. |
| `Shutdown(Both)` | Apply both operations on their respective pipes. | Both directions progress through closure independently. |
| `Reset` or peer disappearance | Call `reset()` on both pipes. | Report termination to the surviving peer and wake its waiters. |

A closed direction stays closed.
The backend changes pipe state before delivering the corresponding shutdown or reset event.
A frontend receiving a terminal event ends the connection state and wakes waiters.
During teardown, the framework revokes queues and notifications for the removed attachment.
The backend handles outstanding requests, releases control handles, and retains bounded retirement records until old work and events have been cleaned up.

## 5. End-to-end example

Kernelet A has CID 3 and kernelet B has CID 4.
A service in B listens at `(4, 1234)`.
A client in A calls `connect()`. The two frontends use their attachments for CIDs 3 and 4.

```mermaid
sequenceDiagram
    participant A as Kernelet A
    participant F as TypedIO framework
    participant H as Host vsock backend
    participant B as Kernelet B
    A->>F: Submit ConnectOffer on A TX
    F->>H: Dispatch ConnectOffer
    H->>F: Validate and route ConnectOffer
    F-->>B: Deliver ConnectOffer on B RX
    B->>B: Find listener and reserve a backlog slot
    B->>F: Submit ConnectAccept on B TX
    F->>H: Dispatch ConnectAccept
    H->>F: Validate handshake and request pipes
    F->>F: Create two pipes and prepare endpoint delivery
    F-->>A: Deliver Established on A RX
    A->>A: Install endpoints and complete connect
    F-->>B: Deliver Established on B RX
    B->>B: Install endpoints and enqueue child connection
```

After establishment, the applications in A and B can exchange requests and replies through the two pipes.

1. The application in A sends a request. A's frontend writes the bytes through its `Producer` and commits them on the A→B pipe. B's frontend reads them through the matching `Consumer`, copies them to its application, and returns the space.
2. The application in A calls `shutdown(SHUT_WR)`. A's frontend submits `Shutdown(Send)` on TX. The backend closes the producer of A→B and routes the shutdown event through B's RX.
3. The application in B sees EOF after reading the remaining request bytes. It can still send an application reply through B→A, and A can read that reply.
4. A reset at either side aborts both pipes. Any peer task waiting on I/O wakes and handles the connection termination.

## 6. Failure paths and implementation checks

| Scenario | Expected behavior |
|---|---|
| Multiple local CIDs and peers | Each attachment uses its own queues, slots, and credits. Dispatch within an attachment uses both addresses. |
| TX is temporarily full or submission is rejected | The submit call fails immediately and rolls back provisional local state. The independent RX queue continues to process events. |
| A control request is rejected asynchronously | The error matches the original request and wakes the connecting initiator or releases the listener's reservation. |
| Pipe creation or delivery preparation fails | Neither side observes establishment. Provisional pipes, event capacity, and backlog slots are reclaimed. |
| A destination is removed before publication | Its delivery is canceled and the surviving side receives a failure. Neither side observes a one-sided success. |
| A transfer wraps around the ring or a user copy faults | The committed prefix is preserved, and subsequent reservations can cover the remaining range. |
| Interest is enabled after data arrives, or an event arrives between draining and rearming | The current condition is checked and pending events are serviced. |
| Half-close or reset | A half-closed direction delivers EOF after draining, and the reverse direction remains usable. Reset ends waits on both sides while outstanding access retires safely. |
| Either kernelet initiates the connection | Either side can use its TX to connect. The peer receives `ConnectOffer` on RX, and both sides install endpoints after receiving `Established` on their own RX queues. |
| Attachment removal or instance death | Old handles are rejected, in-flight requests are cleaned up, and the surviving side is notified. Storage becomes reusable after retained access retires. |

Implement the framework queues, pipes, endpoint delivery, and VIRQ first.
Then integrate the Asterinas frontend and host backend and verify communication between two kernelets.
The frontend can reuse the socket structure under `kernel/core/src/net/socket/vsock/`.
Place the framework changes in the corresponding vOSTD and host framework modules.
Tests also cover the existing VirtIO path in regular Asterinas.

## 7. Additional scenario for Linux userspace `AF_VSOCK`

This scenario connects a kernelet application to a userspace application on the Linux host.
The host application uses native `socket(AF_VSOCK, SOCK_STREAM, 0)` with the host CID `VMADDR_CID_HOST` (2).
For example, a kernelet with CID 3 can connect to a host service at `(2, 1234)`.
A kernelet CID exposed to Linux userspace must be representable in a Linux socket address.

### 7.1 Linux socket integration

A host kernel vsock transport adapter connects native socket operations to the TypedIO backend and framework pipes.
The Linux vsock core continues to manage host-side listening, connections, and waiting.
The adapter holds one `Producer` and one `Consumer` for each connected host socket and maps I/O, shutdown, and reset to pipe and backend operations.
The adapter installs the host-side endpoints. The kernelet frontend continues to receive `Established` on RX.

Linux's `struct vsock_transport` provides an integration point.
The exact hooks, their relationship to existing host-to-guest transport registration, and the method for creating inbound child sockets require validation against the target kernel version.

### 7.2 Connection setup, I/O, and wakeups

| Initiator | Listener path | Completion |
|---|---|---|
| Kernelet application | `ConnectOffer` reaches the backend through the kernelet TX. The host adapter finds the Linux listener and reserves a slot. | The backend commits the kernelet's `Established` delivery and host-side endpoint installation. The Linux child socket enters the accept queue once ready. |
| Linux host application | Linux `connect()` reaches the backend through the adapter. The backend finds the destination attachment by CID and delivers `ConnectOffer` on RX. The kernelet listener reserves a backlog slot and replies on TX. | The host completes `connect()` after installing its endpoints. The kernelet enqueues the child connection after installing its endpoints. |

The backend validates a host request using the adapter's identity and the associated Linux socket, then applies the destination attachment's admission policy.
Host-side `send()` and `recv()` access the framework pipes through the adapter.
The adapter passes pipe readiness and terminal events to Linux socket waiters, while the kernelet frontend continues to use VIRQ and `Pollee`.

## 8. Open decisions

- **Connection attempt identity.** The draft carries an `AttemptId`. An alternative is to permit reuse of the same address pair only after old control and RX events have been processed or explicitly invalidated. The design must cover cancellation, timeout, and events delivered but still pending at the receiver.
- **Attachment generations.** The framework can use generations or revocable device objects to invalidate old handles. Vsock control messages use the device identity for validation and carry no separate attachment generation.
- **Delivery to both endpoints.** The design must cover pipe-pair creation, publication on both kernelet RX queues, and races with detachment. The framework interface and the ordering of commit and cleanup still need to be defined.
- **Linux transport integration for the additional scenario.** Validate the integration points on the target Linux version, including readiness notification, listener child sockets, and interaction with host-to-guest transport registration.
- **Implementation parameters and extensions.** Implementation and experiments will determine backlog limits, queue depths, pipe capacities, handshake timeouts, and host-wide quotas. The first iteration covers stream sockets. Transport reset events, live migration, datagram sockets, seqpacket sockets, and busy polling can be evaluated separately.

## References

- [VirtIO 1.2, Section 5.10, Socket Device](https://docs.oasis-open.org/virtio/virtio/v1.2/virtio-v1.2.html)
- [Linux v6.12 `struct vsock_transport`](https://elixir.bootlin.com/linux/v6.12/source/include/net/af_vsock.h)
- [Linux v6.12 `AF_VSOCK` core](https://elixir.bootlin.com/linux/v6.12/source/net/vmw_vsock/af_vsock.c)
