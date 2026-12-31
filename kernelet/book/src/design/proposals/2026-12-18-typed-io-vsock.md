# 2026-12-18 TypedIO Vsock

- Status: Draft
- Author(s): Irissssaa611
- Discussion: Transport selection, endpoint publication and record delivery.
- Affected chapters: [TypedIO](2026-11-08-typed-io-review.md), [vOSTD](../what-vostd-adds-on-top.md) and [stopping a kernelet](../stopping-a-kernelet.md)
- Implementation or experiments: We reviewed the socket code and checked six ways two connections could compete for one waiting slot, plus 9,338 buffer layouts. See [validation](#validation-and-evidence). Kernel tests and performance measurements are still pending.

> This page preserves the design as proposed for review. See [TypedIO](../../typedio/README.md) for the current implementation and interfaces.

## Summary

Two applications in different kernelets on the same host want to talk over a socket.
The host knows which kernelets may communicate. Only the receiving kernelet knows whether an application is listening.

We propose to use [TypedIO](2026-11-08-typed-io-review.md) for the handshake and give each connection two one-way buffers, one for each direction.
This lets the host check permissions and limit memory use during setup. Each driver installs its own reader and writer and configures notifications before exposing the connection to its application.
An ordinary send then needs a copy into the shared buffer and sometimes a wakeup, with no host service routing each packet.
The first version supports byte streams between local kernelets. The [vsock protocol](../../typedio-api/protocols/vsock.md) defines the messages used below.

## Connection establishment

**Where does a peer connect enter the kernel?** Suppose A calls `connect`
with B's CID 7. Today a kernelet can decode the address, but the socket
syscall excludes vsock streams. Enabling that arm alone still fails.
In `kernel/core/src/net/socket/vsock/stream/init.rs`, `InitStream::connect`
rejects every CID except the host's 2 before asking the transport to connect.

Keep the host check for native VirtIO. In a kernelet, reject wildcard
destinations locally and let the router authorize the peer. Select the
[transport module](../../typedio-api/drivers/vsock.md#frontend) at build time.
The existing stream states already use `BoundPort`, `Listener`, `Connection`
and `ConnectResult`. A second implementation of those types preserves
the socket state machine and its error handling. Runtime dispatch would
also allow both transports in one build, but would require a rule for
choosing the owner of a wildcard bind. The first profile gives a kernelet
one vsock attachment and needs no such choice.

A client in kernelet A wants to connect to a service in kernelet B.
A vsock address has two parts. The *context ID* (CID) identifies a kernelet and the *port* selects a socket within it.
Here the client is at (42, 5000) and the service listens at (7, 8000).

> **Listening sockets and backlog.** A server calls `bind` to claim a local address and `listen(fd, backlog)` to start listening. The application may call `accept()` more slowly than clients connect. The *backlog* limits how many connections this listener can hold for the application to accept.
>
> In TypedIO, each offer the listener agrees to takes one slot, even while the driver is still waiting for the endpoints. The child socket keeps that slot until `accept()` takes it from the ready queue. The application can keep using the accepted socket without occupying a backlog slot.

Each kernelet has a driver, the *frontend*. A host service, the *router*, delivers connection requests between drivers.
The router checks that A may contact B. B's driver checks the listening port and decides whether it has space for a new connection.

<pre class="mermaid">
sequenceDiagram
    participant A as Client driver A
    participant H as Host router
    participant B as Server driver B
    A-&gt;&gt;H: Connect to port 8000 on B
    H-&gt;&gt;B: Offer from A
    B-&gt;&gt;B: Reserve a place for the connection
    B-&gt;&gt;H: Accept the offer
    H-&gt;&gt;H: Create two pipes and commit both deliveries
    par Drivers install their endpoints independently
        H-&gt;&gt;A: Writer to B and reader from B
    and
        H-&gt;&gt;B: Writer to A and reader from A
    end
    A-&gt;&gt;B: Send data through the first pipe
    B-&gt;&gt;A: Send a reply through the second pipe
</pre>

**How does B receive an offer it never asked for?** A TypedIO queue returns one result for each request a driver submits.
A has a request to send. B may have done nothing since it started listening.
Without a waiting request there is no result slot in which the router can place A's offer.

B therefore posts a request called `ReceiveEvent` meaning “give me the next event for this device.”
The router can keep it pending without blocking a worker.
This request carries no address or packet buffer.
It reserves room for one typed event, which can belong to any socket on B.

Both drivers use a transmit queue (TX) for sending control messages and a receive queue (RX) for waiting for events.
Filling a single queue with receives would leave no space to send the offer that lets a peer complete one of them.
Separate queues keep sends possible even with every receive slot occupied.

![Connections share the device control queues and use separate buffers for data](typedio-vsock-device.svg)

**What did A learn from a successful send?** The following results answer different questions.
Only the last one can lead to a successful `connect`.

| What A observes | What A can conclude |
|---|---|
| Submitting the offer returns a request ID. | The framework took responsibility for the request. The router may still reject it. |
| A takes `ControlSent` from TX. | The router accepted the offer for delivery. B may still have no listener. Taking this result frees A's TX slot. |
| A takes `Established` from RX for the pending attempt. | The host committed both endpoint deliveries. A can report success after installing its reader, writer and notifications. |

If the router refuses to forward the offer, A gets `ControlRejected` on TX.
If B refuses an already forwarded offer, A gets `Reset` on RX and reports `ECONNREFUSED`. A local timeout reports `ETIMEDOUT`.
The two queues drain independently. A can see the RX result first.
The driver records the pending connection before submitting the offer.
Suppose A's RX worker installs the connection while its TX worker is still asleep.
When the TX worker wakes, it must release the send bookkeeping without putting the socket back into the connecting state.
This Rust pseudocode covers the two possible protocol replies to an offer.

```rust
let attempt = pending_sends.remove(tag); // The TX result has already been popped.
match reply {
    ControlSent => {} // RX owns the connection transition.
    ControlRejected(reason) => fail_if_still_connecting(attempt, reason),
    Event(_) => unreachable!(), // Only RX delivers events.
}
```

The tag identifies a queue request. The attempt number identifies the handshake across both queues.
If a framework error leaves delivery uncertain, fail a still-pending attempt locally and ask the router to reset it.

**Why keep posted receives?** A bounded queue into which the host pushes events directly could avoid a submission for each replacement receive.
It would still need to reserve space at two peers, transfer endpoint ownership and discard unread events safely on exit.
Posted receives reuse the [queue completion](../../typedio-api/vostd/device-and-queue.md#submission-and-completion) and resource cleanup paths for all three.
The price is keeping pending requests and replenishing them.
With just one RX slot, B must post another receive after taking the offer or the host cannot deliver the connection.
The driver replenishes RX before doing work that could block, even when no application is waiting in `accept`.
To decide whether this reuse pays off, compare service calls per connection and memory per idle queue against a direct event queue with the same capacity and delivery guarantees.

<a id="publishing-both-endpoints"></a>

## Publishing endpoints to both peers

**When does B use a backlog slot?** Suppose B's listener has a backlog of one.
B's frontend replies to A's `ConnectOffer` with `ConnectAccept`.
While the host prepares the two pipes, C sends an offer to the same listener.
The ready queue is still empty. Checking only that queue would let B promise the same slot twice.

A counter alone cannot tell B whether a late `Established` belongs to an expired offer.
The [listener](../../typedio-api/drivers/vsock.md#listener-state) keeps two local collections.

- `pending` maps each `AttemptId` to its addresses, mode and deadline. B can remove A's reservation on timeout regardless of the order in which offers complete.
- `ready` holds installed children in the order they became available. `try_accept()` pops the oldest without scanning unfinished attempts.

A single map would need a scan or a second index to find the oldest ready child.
Under one listener lock, `reserve` checks `pending.len() + ready.len() < backlog` and inserts A's reservation before B replies.
B submits `ConnectAccept` after unlocking. Here the only slot belongs to A, so B refuses C.

B checks the reservation on receiving `Established`. Outside the listener lock, it installs the endpoints in a provisional connection, binds both interrupt routes, sets interests, drains events and rearms notifications.
Under the same listener lock, `publish` rechecks the reservation and deadline, removes the pending entry and appends the child to `ready`.
No slot becomes free between these steps. Only then does B notify the application. Taking the child with `try_accept()` frees the slot.

If timeout or setup failure wins, `release_pending` removes just that attempt. B discards late endpoints outside the lock.
Closing the listener blocks new admissions and detaches both collections before B resets the connections.
Reducing the limit preserves existing entries and blocks new offers until occupancy falls below the limit.

**What does the host commit?** A may have a pending `ReceiveEvent` on RX while B has yet to replace the one that delivered A's offer.
If the router completed A's receive first, A could install its endpoints and return from `connect()` even if delivery to B later failed.
Waiting for both frontend drivers to acknowledge installation would add a round trip and make setup depend on their scheduling.

**The framework publishes both `Established` completions at one commit point.**
Neither frontend can retrieve its result before both records are in their respective RX queues.
Each frontend then retrieves its own result and installs its endpoints independently. Local installation can still fail.

If either side lacks a pending `ReceiveEvent`, the router leaves the handshake pending and continues serving other connections.
A lone receive remains available for other events.
Under the router lock, the router selects one pending receive from each peer for the live attempt, then releases the lock before allocating pipes.
It [creates two pipes](../../typedio-api/framework/backend-api.md#host-pipe-control).
A receives the writer for A → B and the reader for B → A. B receives the other two endpoints.
The router stores both `PipeControl` handles in the attempt before staging either reply so it can reset both pipes immediately after commit.

**Who decides between publication and cancellation?** The router creates one `PairGate` per handshake and reuses it across retries.
The framework's [pair operation](../../typedio-api/framework/backend-api.md#paired-publication) and the router's `abort()` call compete to change the open gate to committed or aborted.
Each tuple below pairs a pending RX request with the `Established` reply for that peer.

```rust
let result = HostRequest::<VsockProtocol>::try_finish_pair(
    &attempt.gate,
    (a_receive, reply_for_a),
    (b_receive, reply_for_b),
);
```

The router calls `try_finish_pair()` without holding the router lock.
The framework prepares all four endpoint transfers before taking the gate lock.
If the gate is open, it locks both attachments and queues in [fixed order](../../typedio-api/framework/backend-api.md#commit-ordering) and rechecks the attachment generations, cancellation state, credits and recipient grants.
It commits both replies and marks the gate committed before releasing any lock.
If `try_finish_pair()` returns `Err`, that call publishes neither reply. The framework rolls back staged transfers and returns both input pairs and the failure reason to the router.

Suppose A times out locally and sends `Reset`. The host may still commit both results before the router processes that message.
The router uses the result of `attempt.gate.abort()` to decide which resources to release.

| Event | Required outcome |
|---|---|
| B cancels only the selected RX request during preparation. | The router finishes the canceled request, rechecks the other receive before returning it to its pool and discards the provisional pipes. Once both receives are available, it may retry with fresh pipes and the same open gate while the handshake is live and before the original deadline. |
| The router aborts the handshake and `abort()` returns `true`. | Publication is impossible. The router returns live receives to their pools, releases unpublished resources and sends `Reset` to surviving waiters. B releases any matching pending reservation. This path also handles permanent setup failure before commit. |
| The router processes a reset or expiry and `abort()` returns `false`. | Both results have committed. The router resets both pipes. A frontend that has already abandoned the attempt releases any endpoints it retrieves later. |
| B retrieves `Established` but cannot register notifications. | B undoes partial registrations, drops both endpoints, releases the matching pending slot and sends `Reset`. If A already returned from `connect()` successfully, A observes a connection reset. |

**Why an address pair alone is insufficient.** A can reuse its local CID and port to reconnect to the same destination before the first attempt's `Reset` arrives.
Every offer carries a fresh 64-bit [`AttemptId`](../../typedio-api/protocols/vsock.md#addressing-and-connection-identity), echoed in the handshake events.
The host assigns the high 32 bits when it creates the initiating attachment. A's frontend increments the low 32 bits for each offer and must reattach before the counter wraps.
A restarted frontend can begin at one under a new attachment epoch.
Both drivers check the full ID before changing socket state. They release endpoints from stale replies without disturbing the current attempt.

Calling `Queue::cancel()` on A's TX request cannot recall a `ConnectOffer` the router has already forwarded.
When abandoning the handshake, A's frontend queues a `Reset` for that attempt ahead of new offers, retaining it if TX is full.
Before returning `ControlSent` for the offer, the router [reserves storage for one terminal event per peer](../../typedio-api/drivers/vsock.md#backend).
If B never receives the reset, B's frontend releases the matching pending reservation when its local deadline expires.

## Established I/O

A now sends `Hello` followed by `World`.
B can read `Hel` and then `loWorld`.
A byte stream preserves the order of the bytes, so the receiver has no need for a packet header marking the boundary between the two sends.

> **Flow control.** A sender must stop before it overwrites unread data. A packet transport can send a *credit update* telling the sender how much space the receiver has freed.

With a shared [byte pipe](../../typedio-api/vostd/byte-pipe.md), B returns space by advancing its read position.
For example, after A writes six bytes into an eight-byte pipe, only two bytes are free.
When B consumes four, A can use six.
An independent packet credit counter could still say two and stall a writer that has room.
Use the pipe as the sole source of available space.

A writer first reserves a free range, copies bytes into it and then commits the number actually copied.
Only the commit makes those bytes visible to B.
If copying from the application faults after three bytes, a stream can publish those three and return a short count.
A fault before any progress returns the error. A peek releases a read reservation without consuming data.

Copying application memory may block. If a writer held the socket lock throughout the copy, a reader on the same socket could stall too.
The driver takes a reference to the endpoints under that lock, then serializes reads and writes separately.
Under a short lock the driver borrows the endpoint for that direction, then unlocks before copying.
It returns the endpoint before waiting for data or space.

This requires a change in `stream/mod.rs`. Today `try_send` and `try_recv`
borrow a mutable connected stream through the state guard for the whole call.
In the kernelet build only, take a shared reference to the installed connection
and release that guard before copying. Keep the pending connection unique
so only one caller can consume the connect result.

Two writers expose a second race. The second can find the producer busy
while the pipe still has space. If the first finishes without filling it,
no transition from full to writable will wake the second. Restoring the
endpoint therefore also refreshes socket readiness and wakes eligible
waiters. The [driver contract](../../typedio-api/drivers/vsock.md#connected-io)
covers IRQ delivery while a copy owns the endpoint.

If the peer resets the pipe during a copy, the final commit fails and the unpublished bytes are discarded.

**A sleeping writer still needs a wakeup.** If B reads between A's check for space and A going to sleep, A might wait indefinitely.
A registers its interest and its local waiter, then retries the operation before sleeping.
A wakeup tells it to try again.
For `poll`, which asks whether I/O could proceed now, register the waiter and [query current readiness](2026-11-08-typed-io-review.md#notifications-and-readiness) without consuming notification events.

**Optional record mode.** Some applications need each send to remain a separate message.
For a sequenced-packet socket (`SOCK_SEQPACKET`), the same three-byte receive returns `Hel`, discards `lo` and reports truncation.
The next receive starts at `World`.
This changes both publication and waiting, so the first release keeps this mode disabled.

A six-byte record can fit in four free bytes at the end of a ring plus four at the beginning.
Two separate commits could expose a header before its body.
The [exact reservation](../../typedio-api/vostd/byte-pipe.md#exact-reservations) claims both spans and publishes them together.
A failed copy drops the entire claim.
The receiver validates the length against the negotiated limit and committed bytes before consuming the record.
A peek or copy fault leaves it intact. A malformed record ends the connection.

A sender waiting for 200 bytes also needs a different wakeup from a caller polling for ordinary writability.
As free space grows from 100 to 200, the pipe stays writable throughout.
Track the first waiting writer's requested size separately, replace it when that writer leaves, and wake the next eligible writer in order.
The [record format and socket flags](../../typedio-api/protocols/vsock.md#data-endpoint-delivery) specify the limits for both directions.

## Shutdown and recovery

A finishes a request and calls `shutdown(SHUT_WR)` while waiting for B's reply.
Closing A's writer lets B drain the published bytes and then see end-of-file.
B can still reply through the reverse pipe.
Closing a reader wakes its peer's writer with a broken pipe.
Neither operation needs a free TX slot.

A reset discards unread data and wakes both directions with `ECONNRESET`.
It must work even when both pipes are full.
If a kernelet exits halfway through a copy, revoke its access to new operations and retain storage until the active copy ends.
Release the connection record when both directions have terminated and all pending deliveries and accesses have drained.

Removing the device affects all sockets on that attachment.
The framework signals removal independently of RX capacity.
The frontend stops submissions, wakes local waiters, drains accepted results, releases stale endpoints and disconnects interrupt handlers.
Closing either control queue takes its sibling offline as well.

## Validation and evidence

A bounded check modeled two offers and the corresponding local installations at B, with backlog one, no `accept()` calls and no installation failures.
For each client, the offer precedes its installation step. A rejected offer makes that step a no-op.
An admitted offer reserves a slot. The installation step replaces the reservation with a ready child.
Counting only ready children overfilled the backlog in four of the six interleavings, precisely those where both offers preceded the first installation.
Counting pending reservations and ready children together prevented overflow in all six.
This checks the listener's accounting under serialized transitions. Listener closure and late events still require implementation tests.

A small Python enumeration exercised the two-span copy for every capacity C from 5 through 32, every starting index i in [0, C) and every record length n from 5 through C. Write the byte sequence 0 through n − 1, splitting at `min(n, C - i)`. Read back byte j at `(i + j) % C`. All 9,338 layouts reproduced the input. This checks the split arithmetic, including a split header. It leaves publication ordering and concurrent access to implementation tests.

| Scenario | Behavior to verify |
|---|---|
| Two connections on the same device transfer data and one stops reading | The full buffer on one connection leaves the other connection free to use its own buffer. |
| Posted receive requests fill the RX message queue | The frontend can still submit a send request if TX has space. |
| The queue rejects a submission, the backend later reports an error, or the listener refuses the connection | The initiator stops waiting. If the listener reserved a backlog slot, it releases the slot exactly once. |
| Deliver `Established` before the TX worker sees `ControlSent`. | The late acknowledgment releases its send record and leaves the installed socket intact. |
| Connect to an authorized peer with CID 5 in each build | TypedIO submits an offer. The native host-only check still returns `ENETUNREACH`. |
| Stall a writer during a copy with space left, then start a reader and another writer | The reader can progress. Returning the producer wakes the second writer without a peer read. |
| Cancel one posted receive during pair preparation, then replace it. | Neither old reply is visible. A live attempt can retry with the same gate before its deadline. |
| The listener agrees, but only one side has an available RX receive request | Neither side can retrieve `Established`. Setup can resume when the other side posts a receive request. If the handshake expires while still waiting for the missing receive, B releases the pending slot. |
| Two offers reach a listener with backlog one before the first installation completes. | B refuses the second offer. Installing the first child leaves one slot occupied until the application takes it. |
| Reserve A then C with backlog two. Publish C first, then expire A and deliver A's result late. | Only C makes the listener readable. A's late result releases its endpoints. One accept returns C, the next returns `EAGAIN`. |
| B fails to bind the second interrupt route after both replies commit. | B unbinds the first route, releases the endpoints and pending slot, and sends `Reset`. No child enters the ready queue. |
| A times out locally, but the host commits both replies before processing A's reset. | `abort()` returns `false`. The router resets both pipes. A discards the late endpoints. |
| The gate is aborted or an attachment is removed before the framework commits the pair. | Neither frontend can retrieve an `Established` result for that attempt. The framework rolls back staged transfers and the router releases provisional resources. |
| A device is removed immediately after both `Established` replies commit. | Reset both pipes. A frontend that installed its endpoints observes reset. A frontend that has abandoned the attempt discards any late delivery. |
| B closes its listener and rebinds the port before the old result arrives. | The new listener receives no child from the old attempt. B releases the stale endpoints. |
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

## Open questions and decision

- Does paired publication justify the cross-queue critical section? Measure time holding both locks and handshake tail latency with one delayed receiver. Compare independent delivery plus immediate reset under the same delayed-RX workload. Changing the success guarantee requires an explicit protocol decision.
- Which queue depth, handshake deadline and pipe capacity fit the deployment? Sweep them under connection churn and report idle memory, refused work and time to reclaim after peer exit. Include stalled consumers.

Pending review. Enable streams after the two-sided cancellation and teardown tests. Gate record support on the socket result and wraparound tests.
