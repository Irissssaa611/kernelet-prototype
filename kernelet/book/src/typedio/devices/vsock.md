# TypedIO-vsock

TypedIO-vsock provides bidirectional communication between two kernelets on the same Linux host. A service in one kernelet listens on a vsock address, and a client in another kernelet connects to it. The two sides exchange connection requests and replies through their device message queues. Once the connection is established, they transfer data through its shared buffers.

This chapter describes the proposed design. See the [Vsock protocol specification](../interface-spec/vsock-protocol.md) for message and configuration types.

> **Interfaces used in this chapter**
>
> - **Address family and socket type.** Applications pass `AF_VSOCK` as the first argument to `socket()` to address sockets by CID and port. The CID identifies a communication context, such as a kernelet, and the port identifies a socket within that context. The second argument selects the transfer semantics. `SOCK_STREAM` provides an ordered byte stream. `SOCK_SEQPACKET` delivers ordered messages and preserves the boundaries of individual sends. Both types use the same address format.
> - **Application calls.** `socket()` creates a socket. A server calls `bind()` to bind an address, `listen()` to start listening, and `accept()` to retrieve an established connection. A client calls `connect()` to initiate a connection. Once connected, both sides use `send()` and `recv()` to transfer data and `shutdown()` to close a direction.
> - **Connection setup messages.** `ConnectOffer` is the initiator's request. `ConnectAccept` indicates that the listening frontend agrees to the connection. `Established` delivers the pipe endpoints to both frontends.
> - **Pipes.** `Producer` is the write endpoint and `Consumer` is the read endpoint. The backend holds `PipeControl` to close or reset a pipe.
> - **Framework.** The backend uses `HostRequest::caller()` to inspect the request origin verified by the framework. The frontend calls `rearm_irq()` to re-enable interrupt delivery once the framework has checked for pending events.

## 1. Design overview

The host configures a vsock device attachment for a kernelet and assigns its local CID, permitted peers, and resource limits. The CID and port form the vsock address `(CID, port)`.

> **Device-level queues in VirtIO-vsock**
>
> Each VirtIO-vsock device has three queues. TX and RX carry control packets and data packets for multiple connections. The third is a device-level event queue through which the device reports a transport reset to the driver. A transport reset affects all established connections on the device.

**TypedIO-vsock gives each device attachment two message queues, TX and RX, shared by multiple connections.** When an attachment is removed, the framework sets `QueueEvents::REMOVED` and notifies the frontend through a virtual interrupt. The flag is independent of message queue slots and covers device removal without a dedicated device event queue. See [directional shutdown, reset, and teardown](#43-directional-shutdown-reset-and-teardown) for the removal procedure.

The device tracks whether it is ready and can accept new requests. Each connection tracks whether it is established and whether data can still flow in either direction. Connection A and Connection B in the figure are two connections on the same device. Each has its own send and receive buffers.

![Two connections share the device's TX and RX message queues. Each connection has its own data buffers and state.](typedio-vsock-device.svg)

TX and RX in the figure are relative to the local frontend. Within a connection, the local send buffer is the peer's receive buffer. A separate pipe carries data in the reverse direction.

**Why separate message queues from data buffers?**

**1. Sharing TX and RX between control packets and data packets would require framework and backend dispatch for each batch of application data.**

In the Linux VirtIO-vsock receive path, the receiver uses the packet header to find the socket, then places the data in that connection's receive queue. All connections can reuse the device's TX and RX queues. If TypedIO used the same scheme, each batch of data would go through the framework to the backend for dispatch to the connection. This would leave the kernelets' ability to share a connection buffer unused on the data path.

**2. Why do control messages and application data use separate mechanisms?**

A shared buffer can carry control messages and application data, but connection setup still needs a way to reach the intended peer. If a deployment names A and B in advance, the host can preconfigure a shared region for them. In a general vsock connection, the host learns the peer from the destination `(CID, port)` in the connection request. The framework can determine which two instances should receive access to the connection buffer only after it receives that request.

Another option is for A and B each to share a region with the host. A writes the request to its region. The host checks permissions and quotas, copies the request into B's region, and notifies B to check for a local listener. B's reply follows the reverse path through the host. This arrangement copies the setup messages and uses device-level buffers. Once B agrees, the framework still needs to allocate a shared buffer for the connection.

**Benefits of separation.** Routine data transfer avoids submitting each batch to a device queue, looking up its connection in the backend, and forwarding it. The sender uses the free space in its pipe to determine how much it can write. The receiver makes space available again as it consumes data. A full buffer on one connection leaves other connections free to use their own buffers. Application data also leaves the device message queue slots available for control traffic.

**Buffer allocation and reclamation.** The framework allocates two unidirectional pipes for an approved connection. The buffers may come from a common host memory pool. Each connection is charged for the capacity actually allocated, so idle connections can still occupy memory. A failed connection attempt releases provisional resources. When a connection ends, the framework reclaims the buffers after existing accesses finish.

**How are control events ordered with data?**

- **Connection setup.** The framework commits both `Established` deliveries before either side can observe success and start sending.
- **Normal half-close.** Suppose A calls `send()` and then `shutdown(SHUT_WR)`. A close message on a separate queue could reach B before B gets to read the pipe. One option would be to carry the final write position in the message, so B could read up to that position before returning EOF. The proposed design uses the pipe's own closure state. A commits its final bytes or complete message, then closes the write end of the A→B pipe. B returns 0 from `recv()` once the write end is closed and it has drained all committed data.
- **Abortive reset.** A reset can stop reads and writes and discard unread data. It must also work when the data buffer is full.

**Both socket types use byte pipes, with one pipe per direction.** The host framework manages each pipe's buffer. The sender holds the `Producer` and the receiver holds the `Consumer`. See [Byte Pipes](../byte-pipes/README.md#pipe-structure) for the common design.

## 2. Asterinas frontend

The frontend maintains local socket and connection state. It wakes waiting tasks when a connection is established, I/O becomes ready, or the connection closes.

### 2.1 Device and socket state

The frontend uses [TypedIO device discovery](../protocol/discovery.md#discovery) to obtain a device handle. It reads the local CID and resource limits, opens the TX and RX message queues, and binds an interrupt. On an incoming connection request, it looks up a local listener by the destination address. To find an existing connection, it uses both the local and peer addresses. See the [host vsock backend](#4-host-vsock-backend) for how it distinguishes attempts on the same address pair.

> **`VsockSpace` in Asterinas**
>
> `VsockSpace` is the kernel object that manages local vsock ports and sockets. It holds the port allocation, listener, and connection tables, as well as the VirtIO device. The existing `bind()` path reads the device's CID through `VsockSpace`, checks that the address is local, and then checks port availability. The port allocation and listener tables are indexed by port number, which is sufficient for the current single-device implementation.

**Both transports share Asterinas's port allocation, accept queue, and task waiting logic.** Initialization selects the transport for that run. The common socket layer manages port usage, accept queues, retries for blocking calls, and `poll()` wakeups. Each local CID has its own port and listener tables, so different devices can listen on the same port number. The VirtIO transport handles protocol packets, receive credits, and handshakes. The TypedIO transport handles device messages and pipe endpoints. For `connect()`, the common layer binds a local port and registers the wait. The VirtIO path sends a connection request packet, while the TypedIO path submits a `ConnectOffer`. Once TypedIO receives `Established` and installs the endpoints, it reports success to the common layer, which updates socket state and wakes the application. Readiness, directional shutdown, and connection errors are reported across the same interface.

Asterinas currently routes `socket(AF_VSOCK, SOCK_STREAM, 0)` to the VirtIO-vsock frontend only when the `kernelet` feature is disabled at build time. The TypedIO frontend adds both socket types to `socket()` in kernelets. It uses the initiating socket's type for `connect()` and gives the child socket returned by `accept()` the listener's type.

A device serves requests after initialization succeeds. During removal, the frontend stops accepting new connections and ends affected connections before releasing device resources. If initialization fails, it can clean up immediately. A connection can be connecting, established, closing, or terminated. Setup failure or reset can move it directly to the terminated state. A listener maintains its own state and can accept multiple connections. Each connection also tracks which directions are closed and which error to report to the application. For example, an application that closes its write end can still read from its peer, and the connection remains established. A timeout and a reset can both end a connection and report different errors to the application.

### 2.2 Message submission and reception

| Queue | What the frontend submits | What the frontend gets on completion |
|---|---|---|
| TX message queue | A connection request, reply, or other control message | Confirmation that the backend accepted the message, or a reason for failure |
| RX message queue | A receive request. The frontend posts another after taking a result. | A peer message or the connection's pipe endpoints |

A TypedIO queue returns a result by completing a request. The frontend posts receive requests on RX in advance. When the backend has a message, it returns it as one of those requests' results. This lets a listening frontend receive connection requests and process handshakes before the application calls `accept()`. TX and RX use the same [queue submission and completion interface](../request-pipeline/queue-submission.md#the-queue-contract). The [vsock protocol specification](../interface-spec/vsock-protocol.md#vsockrequest) defines the two request types.

The frontend records the request tag and associated pending operation before submitting, since the result can arrive before the submission call returns. If submission fails immediately, the frontend rolls back any resources reserved for that operation. If an accepted request later fails, the frontend uses the tag to locate the operation and clean up. When a handshake failure notification arrives concurrently, each resource is released exactly once.

A listening socket can retain only a bounded number of connections awaiting acceptance. This limit is the backlog. The initiator includes its socket type in `ConnectOffer`. The receiving frontend locates the corresponding listener, checks that the types match, reserves a backlog slot, and replies with acceptance. After receiving `Established`, each frontend selects the data transfer mode for the agreed socket type and installs its pipe endpoints. The listening side enqueues the new connection for `accept()`, and the initiating side completes `connect()` successfully. If the connection is rejected, canceled, or times out, the initiator wakes the task waiting for the result. The listening side releases its backlog slot if it reserved one.

### 2.3 Data transfer and waiting

> **`SOCK_STREAM` and `SOCK_SEQPACKET`**
>
> The second argument to `socket()` selects the transfer semantics. Both types establish a connection and deliver bytes reliably in order. Suppose a sender successfully sends `Hello` and then `World`, and both sends have arrived by the time the receiver reads.
>
> - **`SOCK_STREAM` (byte stream).** The receiver sees the continuous sequence `HelloWorld`. One `recv()` can read all 10 bytes, or it can read the first 3 bytes, `Hel`, and continue with `loWorld` on subsequent reads. Applications can define message boundaries using a length field or delimiter.
> - **`SOCK_SEQPACKET` (ordered messages).** The receiver sees `Hello` and `World` as two messages. Even with a 10-byte receive buffer, the first `recv()` reads `Hello` and the second reads `World`. If the first receive provides only 3 bytes, an ordinary receive copies `Hel` and consumes the entire first message. The next receive starts at `World`.

For either type, the sender uses a `Producer` to reserve space, copy data, and commit the write. The receiver can read the data through its `Consumer` after commit. When the receiver commits its read, the sender can reuse the freed space. See [Reservations and Transfer](../byte-pipes/reservations-and-transfer.md) for the common rules.

**`SOCK_STREAM` reads and writes bytes.** An operation may read or write a prefix using the available data or space, and returns the actual number of bytes transferred.

**`SOCK_SEQPACKET` reads and writes messages.** A nonempty send corresponds to one record. The record header carries the payload length and flags to deliver to the peer, such as `MSG_EOR`. The sender reserves space for the header and payload, writes both, and commits once. A write failure or cancellation before commit discards the entire record. A payload above the limit for that direction returns `EMSGSIZE` immediately. A zero-length send returns 0 and writes no record.

The reader gets the first message's length from the record header, checks it against the directional limit and the number of committed bytes, and then delivers the payload. An ordinary receive returns the space occupied by the entire record even if the application reads only part of the message. An invalid record resets the connection as a protocol error. See the [protocol's data mode](../interface-spec/vsock-protocol.md#vsockdatamode) for truncation, peeking, and the end-of-record flag.

If the connection is open and the operation temporarily cannot make progress, a nonblocking call returns `EAGAIN`. A blocking call registers the waiting task and the condition it needs, then checks the condition again. A `SOCK_SEQPACKET` socket is readable when a complete message is available. A task waiting to send wakes when there is room for its entire record. The pipe notifies the frontend through a virtual interrupt (VIRQ). Asterinas's `Pollee` tracks socket readiness and wakes tasks. The task retries after waking because another task may already have used the data or space.

The frontend serializes concurrent I/O on the same endpoint and coordinates it with shutdown and release. A task commits or abandons an outstanding reservation before it sleeps. The frontend copies application data outside the connection table lock. When the peer closes its write end, the reader drains the committed data before returning EOF. See the [directional shutdown rules](#43-directional-shutdown-reset-and-teardown) for details.

## 3. vOSTD and host framework

vOSTD provides device handles, queues, byte pipes, and interrupt notifications to kernelet frontends. The host framework checks whether callers can access the resources a request uses, enforces resource limits, and retains resources until operations finish. It also cleans up resources when a kernelet stops. The backend handles vsock rules such as CID and port permissions and handshake validity. This division lets the framework apply the same security checks to queues and pipes for different devices. See [TypedIO responsibilities](../architecture.md#responsibilities) and the [trust boundary](../architecture.md#trust-boundary).

### 3.1 Device discovery, queues, and credits

The frontend opens TX and RX message queues separately for each attachment. The framework binds the role when opening each queue, and the host checks requests against that role. TX accepts only `SendControl`, and RX accepts only `ReceiveEvent`. The queues have separate request limits. A pending RX request can wait for a long time without consuming a TX credit. The frontend posts receive requests up to the depth actually granted. The framework reserves a completion slot for each request it accepts. To deliver a message, the backend also needs a receive request posted on the peer's RX queue. See [opening a queue](../protocol/discovery.md#opening-a-queue) and the [Queue API](../interface-spec/queue-api.md).

When a device attachment is removed, the framework rejects new requests through old handles, sets `QueueEvents::REMOVED`, and notifies the frontend through the bound VIRQ. The flag is stored in the queue event state, so `take_events()` can report it even when the queue is full. A running frontend stops submitting requests, drains the remaining completions, and unbinds the interrupt. The host performs cleanup if the kernelet has already stopped. After reattachment, the frontend uses discovery to obtain handles for the new generation. See [queue events](../request-pipeline/irq-and-draining.md#event-flags-and-draining) and [attachment generations](../protocol/discovery.md#reconfiguration-and-generations).

### 3.2 Pipe creation, endpoint delivery, and quotas

Once the listening frontend agrees, the backend asks the framework to create two unidirectional pipes. The framework checks resource quotas and prepares one write endpoint and one read endpoint for each side. The backend retains a `PipeControl` for each pipe to close or reset it. The framework delivers the endpoints through the [TypedIO resource transfer mechanism](../protocol/transfer.md#what-crosses-the-boundary). An endpoint is transferable only after its outstanding reservation ends. See [Endpoint transfer and drop](../byte-pipes/lifecycle-and-notifications.md#endpoint-transfer-and-drop).

For a `SOCK_SEQPACKET` connection, the backend derives a payload limit for each direction from the pipe capacity actually allocated. The largest payload and its record header must fit together. Setup fails if either pipe cannot hold the header plus one payload byte. Each `Established` delivery carries the limits for the recipient's send and receive directions. The current [byte pipe reservation](../byte-pipes/reservations-and-transfer.md#reservation) may return a shorter contiguous span. When a complete message wraps around the end of the ring, the pipe needs to expose both spans in one reservation and commit them together. This way, the receiver can see only complete records.

**Both `Established` deliveries are published together.** If the backend called `HostRequest::finish()` for A's receive request first, A's `connect()` could already have returned success when B's device is removed, leaving B without its endpoints. The framework stages the pipes and both completions within resource limits. The backend takes one submitted RX request from each side. If a receive request is temporarily unavailable, the backend keeps the pending delivery in a bounded list and retries once both sides can receive, up to the handshake timeout.

The backend serializes publication with handshake cancellation. In the same commit, the framework verifies both attachment generations and the validity of both receive requests. It writes both completions before either side can retrieve one and then issues notifications. The framework orders device removal, receive request cancellation, and paired publication. The common `HostRequest::finish()` publishes one completion at a time. The backend therefore uses [`HostRequest::try_finish_pair()`](../interface-spec/backend-api.md#hostrequesttry_finish_pair) for the paired delivery. One implementation to validate prepares the buffers and endpoints first, then acquires the two RX publication locks in a fixed order. The commit and device removal share the synchronization boundary for the generation check. The framework releases the publication locks only after both results are written, so no frontend can retrieve a result between the two writes.

| First operation to take effect | Handling |
|---|---|
| The backend records handshake cancellation, a receive request is canceled, or the device becomes invalid | Paired publication fails. The framework rolls back endpoint delivery. It returns valid receive requests to the pending list and completes the others under the common queue rules. The backend ends the handshake and frees provisional resources. Neither side observes success. |
| Both deliveries are committed | The frontends may retrieve the results separately. A later cancellation or removal follows the established connection's reset path. Before installing the endpoints, the frontend verifies that its local attempt is still valid. |

The framework limits queue slots and buffer usage per attachment, per kernelet, and across the host. The backend bounds the number of pending handshakes, held messages, and records awaiting cleanup. It preserves the resources needed to terminate and clean up admitted connections even under a high load of new requests.

### 3.3 Notifications and resource lifetime

When a queue has a new result or a pipe becomes readable or writable, the framework records the event and notifies the frontend through a VIRQ. For example, B frees space when it reads from A's full send buffer. If A only starts waiting for writable space after that read, the framework needs to check immediately whether space is already available. After processing its current events, the frontend calls `rearm_irq()`. The framework checks again for pending events. If there are any, the frontend keeps processing them. Otherwise, the framework re-enables interrupt delivery. See [pipe readiness and closure notifications](../byte-pipes/lifecycle-and-notifications.md#readiness-and-notification) and [the rearm handshake](../request-pipeline/irq-and-draining.md#the-rearm-handshake).

A pipe's current writable condition is that at least one byte can be written. A `SOCK_SEQPACKET` sender may need to wait for a specific amount of space. For example, a 200-byte record becomes writable when free space increases from 100 to 200 bytes, even though the pipe already had free space. The frontend must be able to register the required byte count. The framework checks the available space at registration and notifies the frontend once it reaches the threshold. For `poll()`, writable means the shortest nonempty record fits. A blocking send waits for the size of its own record.

A connection can end before the buffer is safe to release. For example, one side might be copying data out of the buffer when the backend resets the connection. The framework prevents new accesses and retains the memory still in use. It reclaims or reassigns the memory after existing accesses end, references are released, and access rights are revoked. See [Lifetime and Resource Bounds](../dma-and-resources/lifetime-and-bounds.md#death-and-teardown).

## 4. Host vsock backend

When the host configures a vsock device, it selects the backend to handle that device's requests. The framework checks that each request satisfies the device access rules before dispatching it to the backend. The backend routes requests by address, tracks handshakes and connections, and temporarily holds messages that cannot yet be delivered. See [Backend Dispatch](../request-pipeline/backend-dispatch.md#registration).

### 4.1 Routing and connection identity

The backend uses [`HostRequest::caller()`](../interface-spec/backend-api.md#hostrequestcaller) to find which kernelet submitted the request and which attachment it used. It first checks that the source CID in the message matches the attachment's configured CID. It then resolves the destination CID to the peer device and checks whether the sender may access that peer and port. When the request arrives, the peer frontend checks whether an application is listening on that port.

The backend looks up a connection by both `(CID, port)` addresses. Replies reverse the source and destination addresses, which the backend associates with the same connection. The initial design uses `AttemptId` to distinguish repeated attempts on one address pair. An earlier reply, reset notification, or endpoint delivery may still be queued at the receiver. Requiring all old messages to be consumed before reconnecting would make a new connection depend on the peer's queue progress. With `AttemptId`, both sides can validate messages against the current attempt, and a frontend can release endpoints from an old attempt. The framework tracks attachment generations separately to recognize stale handles to removed devices.

### 4.2 Handshake and message delivery

| Connection setup step | Backend action |
|---|---|
| `ConnectOffer` (connection request) | Check addresses, permissions, the requested socket type, and resource limits. Record the attempt and its type, then forward the request to the listener. |
| `ConnectAccept` (listener acceptance) | Confirm that the attempt is still valid, then ask the framework to create the pipes and prepare endpoints for both sides. |
| The framework has committed both endpoint deliveries | Mark the connection established and retain the two pipe control handles. The framework delivers the endpoints to both sides through their message queues. |
| Failure, cancellation, or timeout | End the attempt, release provisional resources, and notify any initiator still waiting or listener that needs to release a backlog slot. |

For example, if A cancels while waiting for B, B's acceptance may still arrive later. The backend records the state of the attempt and checks whether A canceled before deciding whether to establish the connection. The framework creates the pipes and delivers their endpoints at the backend's request. If a framework operation can block, the backend rechecks that the attempt is still active when the call returns, since A may have canceled in the meantime.

To send a peer a message, the backend returns it as the result of a posted receive request on the peer's RX queue. If the peer has no available receive request, the backend holds the message within a bounded queue and continues processing other connections. If a request itself is invalid, the backend reports the error in the completion to its submitter. If an accepted handshake later fails, the backend notifies whichever sides need to clean up. The initiator ends its `connect()` wait, and the listener releases its reserved backlog slot.

### 4.3 Directional shutdown, reset, and teardown

**On a half-close, the reader drains the data already sent before observing EOF.** For example, A writes a request and calls `shutdown(SHUT_WR)`. A commits the last bytes or complete message, then closes the write end of the A→B pipe. With `SOCK_SEQPACKET`, B receives the messages committed before closure one at a time. Any uncommitted record is discarded. Even if B receives the closure notification first, it continues reading until it has drained all committed data from the pipe. Its next `recv()` then returns 0 for EOF. B can still send a reply through B→A. The pipe's own directional state represents the half-close. B checks whether the producer has closed and whether it has read all committed data before returning EOF. See [Closing](../byte-pipes/lifecycle-and-notifications.md#closing).

`SHUT_WR` closes the local `Producer`, `SHUT_RD` closes the local `Consumer`, and `SHUT_RDWR` closes both. When the read end closes, the peer frontend handles `CONSUMER_CLOSED` by updating the socket's send state and waking waiters. If a write races with closing the write end, the order of commit and closure determines the outcome. Data committed before closure remains readable. A write that has yet to commit is discarded once closure takes effect.

> **Transport reset in VirtIO-vsock**
>
> For example, after a guest migrates, the device sends `VIRTIO_VSOCK_EVENT_TRANSPORT_RESET` on the dedicated event queue. The queue has its own event buffers, allowing notification independently of the data queues. The guest driver ends established connections, rereads the device's CID, and keeps existing listeners operational with the current CID.

**An abortive reset ends the entire connection.** The backend resets both pipes, stops new reads and writes, and discards unread data. A frontend that already holds the pipes must receive the reset as a terminal pipe event. This lets it wake tasks waiting for I/O and report an error even when the data buffers and device message queues are full. A side still handshaking without pipe endpoints receives `Reset` on RX. If the device is removed or the kernelet exits, the framework revokes access to the attachment and the backend ends affected connections. The framework reclaims memory after existing accesses have ended.

**TypedIO-vsock uses the common device removal procedure.** The queue event state holds `REMOVED` independently of the message slots, so the procedure needs no reserved message slot or extra event queue. After observing the flag, the frontend ends handshakes, listeners, and connections on that attachment and wakes waiting tasks. It releases any stale endpoints carried by the completions it drains. Other device attachments can continue serving requests. When the host reattaches a device, the frontend resumes service with handles from its new generation. Applications recreate their listeners and connections as needed. A transport reset that preserves the device and its listeners would require CID handling and listener recovery across migration. That design is deferred until those scenarios are supported.

## 5. End-to-end example

Kernelet A has CID 3 and kernelet B has CID 4. A client in A calls `connect()` to reach a service in B listening on `(4, 1234)`.

```mermaid
sequenceDiagram
    participant A as kernelet A
    participant F as TypedIO framework
    participant H as Host vsock backend
    participant B as kernelet B
    A->>F: Submit ConnectOffer on TX
    F->>H: Dispatch ConnectOffer
    H->>F: Validate and forward the request to B
    F-->>B: Deliver ConnectOffer on RX
    B->>B: Find the listener and reserve a backlog slot
    B->>F: Submit ConnectAccept on TX
    F->>H: Dispatch ConnectAccept
    H->>F: Confirm the attempt and request the pipes
    F->>F: Create pipes and commit both Established deliveries
    F-->>A: Deliver Established on RX
    F-->>B: Deliver Established on RX
    A->>A: Install endpoints and complete connect()
    B->>B: Install endpoints and enqueue the child socket
```

Once connected, A writes its application request into the A→B buffer and commits it. For a `SOCK_SEQPACKET` connection, A commits one complete message per send and B retrieves one per receive. When B consumes the data, A can reuse the freed space. A closes its write end after sending the request. Once B drains the data A sent, its next `recv()` returns 0. B can then send a reply through B→A, which A can still receive. If the connection is reset in mid-transfer, both pipes stop carrying data and waiting I/O tasks wake with an error.

## 6. Failure paths and implementation checks

| Scenario | Behavior to verify |
|---|---|
| Two connections on the same device transfer data and one stops reading | The full buffer on one connection leaves the other connection free to use its own buffer. |
| Posted receive requests fill the RX message queue | The frontend can still submit a send request if TX has space. |
| The queue rejects a submission, the backend later reports an error, or the listener refuses the connection | The initiator stops waiting. If the listener reserved a backlog slot, it releases the slot exactly once. |
| The listener agrees, but only one side has an available RX receive request | Neither side can retrieve `Established`. Setup can resume when the other side posts a receive request. On handshake timeout, reclaim the provisional resources and backlog slot. |
| The listener agrees, then the backend records cancellation or a device is removed before the framework commits `Established` | Neither side observes successful establishment. The framework rolls back endpoint delivery and frees provisional resources. A late message cannot revive the canceled connection. |
| A device is removed immediately after both `Established` deliveries are committed | Handle the removal as a reset after establishment. Endpoints that have yet to be installed can still be released safely. |
| A connection is retried on the same address pair and an endpoint delivery or reset from the previous attempt arrives | The new connection continues independently, and the stale endpoints can be reclaimed safely. |
| A `SOCK_STREAM` initiator connects to a `SOCK_SEQPACKET` listener, or vice versa | Reject the connection before reserving a listener backlog slot or allocating pipes. |
| Two `SOCK_SEQPACKET` messages are sent. The first wraps around the ring, and the receive buffer is smaller than that message. | The first message becomes readable only after publication. A short receive reports truncation and consumes the entire first message. The next read starts at the second message. |
| The pipe has some space but cannot hold the pending `SOCK_SEQPACKET` message, or the payload exceeds the limit | For a temporary shortage, a nonblocking send returns `EAGAIN` and a blocking sender wakes once sufficient space is available. A send over the limit returns `EMSGSIZE`. |
| The sender commits the last bytes or complete message and closes the write end | The receiver drains committed data before EOF. Only committed records are readable, and the reverse direction can still send. |
| A single connection is reset while its data buffer is full | The pipes can be reset and waiting tasks can exit. The memory becomes reusable after active accesses end. |
| A device is removed while the message queues are full | The frontend still receives `REMOVED`, wakes waiting tasks, and drains the remaining completions. Other attachments continue to work. |
| A pipe becomes readable or writable before a task waits, or a new event arrives while the frontend rearms interrupts | The frontend still handles the events and wakes the waiting tasks. |
| Many idle connections are established | Measure the buffer and state usage per connection, and verify that quotas account for actual usage. |

First verify that two kernelets can connect and transfer data in both directions. Then run the same application workload over TypedIO and VirtIO. Use the same total buffer capacity, notification configuration, and threading setup, and compare throughput, latency, and memory usage for idle connections.

## 7. Open details

- **Frontend and framework interfaces.** Derive the Rust declarations for transport integration and queue role parameters from their call sites. Validate the lock order during paired delivery, including concurrent dequeue, receive request cancellation, and device removal.
- **Reconnection and connection termination.** Verify how `AttemptId` is assigned and validated when both sides initiate at once or an attachment is replaced. Verify synchronization between endpoint release and concurrent I/O. The current pipe event definitions describe directional closure. Add a distinct reset cause and define how it maps to socket errors.
- **Message data interfaces.** Define the `SOCK_SEQPACKET` record header encoding, reservation and commit across ring wraparound, and the interface for registering notification for a required amount of writable space.
- **Parameters and future work.** Use experiments to set pipe capacities, allocation policy, message size limits, queue depths, and handshake timeouts. Evaluate datagram sockets (`SOCK_DGRAM`), live migration, and busy polling separately.
