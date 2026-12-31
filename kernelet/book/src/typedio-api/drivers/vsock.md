# Vsock Driver

```rust
//! Discover VsockProtocol, open TX and RX queues and post ReceiveEvent
//! requests before sending a connection offer. Install the endpoints from
//! Established before reporting connection success.
```

**Implementation scope** · Repository paths at `dcf1ae3c6`

| Work | Interface and source |
|---|---|
| Reuse | Keep `VsockSocketAddr` and its `SocketAddr` conversions in `kernel/core/src/net/socket/vsock/addr.rs`. Convert the two local `u32` fields to the protocol types at the frontend boundary. |
| Adapt | Enable the kernelet socket path at `kernel/core/src/syscall/socket.rs` and `kernel/core/src/net/mod.rs`. Under `kernel/core/src/net/socket/vsock/`, adjust the build gates in `mod.rs` and `addr.rs` and connect `stream/mod.rs` to a sibling transport. The native `transport/port.rs` obtains its CID from VirtIO. |
| New | Define the [vsock protocol types](../protocols/vsock.md), including `ContextId`, `Port`, `Address` and `AttemptId`. Implement the router with [queues](../vostd/device-and-queue.md#submission-and-completion), [paired publication](../framework/backend-api.md#paired-publication) and [pipes](../vostd/byte-pipe.md). Start with streams. Record mode also requires socket result changes. |

## Frontend

The following extracts specify the proposed kernelet implementation of
the concrete types already imported by `vsock/stream`. Keep `stream` in both
builds and select the module named `transport` at compile time.

```rust
// In vsock/mod.rs, keep the native transport directory unchanged.
mod stream;
#[cfg_attr(feature = "kernelet", path = "typedio/mod.rs")]
mod transport;
```

Expose `VsockStreamSocket` and the address helpers in both builds.
Dispatch `vsock::init` to the selected module from network initialization.
Enable the stream arm in `syscall/socket.rs` only with an available transport.
Keep `EAFNOSUPPORT` when no usable attachment exists in a kernelet.
In `stream/init.rs` retain the `VMADDR_CID_HOST` restriction only for VirtIO.
Keep the common wildcard port rejection. Reject a wildcard destination CID
with `EINVAL` on TypedIO. Let the router authorize concrete destinations.
The [connection proposal](../../design/proposals/2026-12-18-typed-io-vsock.md#connection-establishment)
explains why this check must change before calling `BoundPort::connect`.

In `stream/mod.rs`, connect `start_connect` to offer submission.
Let `check_connect` report success and `try_accept` return a child only after local endpoint installation.
Route `try_send` and `try_recv` through the installed [byte pipes](../vostd/byte-pipe.md).

Use [`discover::<VsockProtocol>()`](../vostd/device-and-queue.md#discovery) and
read the local CID and queue limits from `Device::config()`.
Open both [queues](../vostd/device-and-queue.md#opening-a-queue) before publishing the local port table.
Use each queue's granted `depth()`. Closing either queue removes the attachment.
If the second open fails, retain the first handle for a retry or tear down the attachment.
Keep receives posted independently of application calls.

Bind the queue IRQs and start a drain worker before exposing the attachment.
Use one local port table per live generation. On setup failure unbind acquired
routes, drain or cancel posted work and discard the unpublished table.

```rust
impl BoundPort {
    /// Transfer this binding into a pending attempt for remote_addr.
    /// Retain a clone of the socket pollee. Return the binding with the
    /// error on immediate failure (EAGAIN for local TX pressure).
    /// Acceptance returns a pending handle, never waits for the peer.
    pub(in vsock) fn connect(
        self, remote_addr: VsockSocketAddr, pollee: &Pollee,
    ) -> Result<Connection, (Error, BoundPort)>;

    /// Install the listener with a bounded backlog and its own wakeups.
    /// Return the original binding on failure, including EADDRINUSE
    /// for a conflicting listener. Do not wait for an incoming offer.
    pub(in vsock) fn listen(
        self, backlog: usize, pollee: &Pollee,
    ) -> Result<Listener, (Error, BoundPort)>;
}

impl Connection {
    /// Return the local address while connecting or connected.
    pub(in vsock) fn local_addr(&self) -> VsockSocketAddr;

    /// Return the peer selected for this attempt.
    pub(in vsock) fn remote_addr(&self) -> VsockSocketAddr;

    /// Borrow this connection's notification source.
    pub(in vsock) fn pollee(&self) -> &Pollee;

    /// Take the pending socket error once under the connection lock.
    pub(in vsock) fn test_and_clear_error(&self) -> Result<()>;

    /// Report whether finish_connect can resolve this attempt now.
    pub(in vsock) fn has_connect_result(&self) -> bool;

    /// Consume the pending handle without waiting. Return Connecting
    /// while pending, Connected after installation, or Failed with
    /// the recovered binding and error after unlinking the attempt.
    pub(in vsock) fn finish_connect(self) -> ConnectResult;
}

/// The socket owns the handle. Workers retain the inner object during setup.
pub(in vsock) struct Listener {
    inner: Arc<ListenerInner>,
}

impl Listener {
    /// Pop the oldest ready child and release its slot. Return EAGAIN
    /// without waiting if a live listener has no ready child.
    pub(in vsock) fn try_accept(&self) -> Result<Connection>;

    /// Update the admission limit under the listener lock. Keep existing entries.
    pub(in vsock) fn set_backlog(&self, backlog: usize);

    /// Return the address of the listening port.
    pub(in vsock) fn local_addr(&self) -> VsockSocketAddr;

    /// Report IN exactly while a child is ready. Consume nothing.
    pub(in vsock) fn check_io_events(&self) -> IoEvents;
}
```

Keep the existing `new_exclusive` and `new_ephemeral` binding rules with
the configured CID. Never rebind a stale port to a replacement generation.
On the initiating side, the connection lock protects the current `AttemptId`, deadline and connect result.
Installation, timeout and failure can each resolve only the matching pending attempt.
The winner unlocks before notifying `Pollee` with `OUT` on success or `OUT | ERR` on failure.
Only `lock_updated_state` consumes the result through `ConnectingStream::into_result`.
Each installed child has its own `Pollee`, which the socket clones on accept.

### Listener state

These proposed private types belong to one listener in the kernelet.
The existing `ListenStream` calls the four `Listener` methods above.

```rust
struct ListenerInner {
    bound_port: BoundPort,
    pollee: Pollee,
    state: SpinLock<ListenerState, BottomHalfDisabled>,
}

struct ListenerState {
    /// Limit on pending.len() + ready.len() for new admissions.
    backlog: usize,
    /// One reservation per accepted offer until publication or failure.
    pending: BTreeMap<AttemptId, PendingConnection>,
    /// Installed children in order of local publication.
    ready: VecDeque<Arc<ConnectionInner>>,
    closing: bool,
}

struct PendingConnection {
    /// Expected incoming addresses.
    flow: Flow,
    /// Data mode selected from the offered socket type.
    mode: VsockDataMode,
    /// Absolute expiry on the local monotonic clock.
    deadline: Duration,
}

impl ListenerInner {
    /// Before ConnectAccept, insert only if open, the ID is vacant
    /// and pending.len() + ready.len() < backlog. Never replace an entry.
    fn reserve(&self, id: AttemptId, entry: PendingConnection) -> bool;

    /// Recheck the live reservation and replace it with the installed
    /// child atomically. Return a losing child for cleanup outside the lock.
    fn publish(&self, id: AttemptId, child: Arc<ConnectionInner>)
        -> Result<(), Arc<ConnectionInner>>;

    /// Return the matching reservation once. Never remove a ready child.
    fn release_pending(&self, id: AttemptId) -> Option<PendingConnection>;

    /// Mark closing and take both collections once. Further calls return None.
    fn close(&self) -> Option<ListenerState>;
}
```

Cap the initial and updated limits at `MAX_BACKLOG`. A smaller limit never evicts entries.
Use the same lock for admission, expiry, publication, accept, resizing and close.
Lookup takes a reference under the port table lock and releases it before locking the listener.
Check the ID, flow, mode and deadline before installation and again in `publish`.
A closed listener or an expired or missing reservation cannot publish a child.
Keep the reservation charged during installation. Submit controls, bind IRQs, notify and destroy endpoints outside the listener lock.

Notify `IN` after appending to `ready` and invalidate cached readiness after a pop.
On rejection, timeout or setup failure, call `release_pending`. Only the caller that removes the entry owns its cleanup.
Run the deadline timer independently of RX progress. Dropping `Listener` calls `close` even if workers still hold references to its inner object.
Unlink only that listener generation from the port table and reset detached attempts outside both locks.

### Control completions

Each TX or RX queue has its own tag table. Before [submission](../vostd/device-and-queue.md#submission-and-completion), insert the TX operation and attempt ID or an RX receive marker under the table lock.
Drop the lock before `try_submit`. On rejection remove the entry locally. On acceptance only the completion consumer removes it, even if the result arrives before the call returns.
Release the table lock before looking up a socket. Match RX events by flow and attempt, since a posted receive belongs to no particular socket.

| Completion | What the frontend learns |
|---|---|
| A sends an offer with TX tag 42 and receives `ControlSent` | The router accepted the offer. Tag 42 retires the TX request. The socket is still waiting unless RX already resolved the attempt. |
| B receives `Event(Control(msg))` | B's own RX tag identifies a posted receive. The destination selects a local listener. B can see the offer before A drains TX. |
| A receives `Established` | The RX tag identifies the receive. The event's `AttemptId` identifies the owner of the endpoints. |

After popping any RX result, including a canceled receive, replenish the pool while the device is live and the driver is running. Use one serialized RX drain in publication order. Repost before potentially blocking socket work.

Failures can occur at three stages. If `try_submit()` rejects the request, the frontend handles the [`SubmitError`](../vostd/device-and-queue.md#errors-and-event-flags) and removes its provisional record for the submission. After admission, `Ok(ControlRejected(reason))` reports a router refusal. An outer `Err(RequestError)` reports framework failure. Canceling a TX request cannot retract a forwarded control. Send `Reset` with the original attempt ID when abandoning a handshake. If the handshake fails after a `ConnectOffer` receives `ControlSent`, the backend sends `Reset` on RX to each side that is still waiting or holds reserved resources. See [`Queue::cancel()`](../vostd/device-and-queue.md#submission-and-completion) for canceling a queue request. The backend records handshake cancellation in the connection attempt's state.

Map `Unreachable`, `Busy`, `Stale` and `Unsupported` to `EHOSTUNREACH`, `EAGAIN`,
`ECONNREFUSED` and `EOPNOTSUPP` for an active connect.
Install pending state before TX submission. RX may establish or terminate the
attempt before the TX completion is drained. A late TX result never recreates
pending state or releases a ready child. On ambiguous TX failure for a still
pending handshake, fail locally and retain a Reset ahead of new offers across
TX pressure.

For a new offer, check the socket type and call `reserve` before sending `ConnectAccept`.
Send `Reset` if the listener is missing, incompatible, closed or full. Ignore a duplicate of a live offer.
On failure to send `ConnectAccept`, queue `Reset` only if `release_pending` returned the reservation.
An incoming `Established` must match a live local attempt. Release stale deliveries.

On `Established`, move the two endpoints into a provisional connection in
worker context. Bind both IRQ routes, set interest, drain and rearm.
On B, call [`publish`](#listener-state) only after both directions are usable.
On A, resolve the matching live connect attempt under its state lock.
Release a losing connection outside the lock.

After commit, importing an endpoint is infallible. Local socket installation can
still fail, for example on IRQ quota exhaustion. Unbind any partial routes,
drop both endpoints, release the matching pending slot, fail the local operation
and queue Reset. Never report local success before both directions are usable.
A peer may already have completed connect and must then observe reset.

### Connected I/O

For kernelet builds, `ConnectedStream` stores an `Arc<Connection>` after
establishment. Clone it in `VsockStreamSocket::try_send` or `try_recv` under
the state mutex, release the mutex and call the selected method below.
The pending handle remains uniquely owned for `finish_connect`.
Keep native `&mut self` forwarding unchanged. Compile the existing
`ConnectedStream` send and receive forwarding methods only for the native path. These shared receivers are
specific to the proposed TypedIO implementation.

```rust
impl Connection {
    /// In task context, transfer a stream prefix from reader to the TX
    /// producer with produce_with. Honor the socket's send flags. Return
    /// the committed count, EAGAIN for no space or a busy writer, EPIPE
    /// for a closed reader, or ECONNRESET for reset.
    pub(in vsock) fn try_send(
        &self, reader: &mut dyn MultiRead, flags: SendFlags,
    ) -> Result<usize>;

    /// Copy an RX prefix into writer with consume_with. For MSG_PEEK
    /// release the claim without advancing. Return zero at drained EOF,
    /// EAGAIN for an empty live pipe or busy reader, ECONNRESET on reset.
    pub(in vsock) fn try_recv(
        &self, writer: &mut dyn MultiWrite, flags: RecvFlags,
    ) -> Result<usize>;

    /// Close the local roles selected by cmd without queue submission.
    /// Repeating a half-close succeeds. A reset reports ECONNRESET.
    pub(in vsock) fn shutdown(&self, cmd: SockShutdownCmd) -> Result<()>;

    /// Return current socket readiness without consuming pipe events.
    /// A temporarily borrowed direction cannot report ordinary readiness.
    pub(in vsock) fn check_io_events(&self) -> IoEvents;
}
```

For zero-length I/O return zero without reserving. Serialize each direction
separately. On a copy fault with zero progress return `EFAULT`. For partial
progress commit only the copied prefix and return its length on success.
A failed commit overrides the count. Hold no spin lock across a user copy.
Return `EAGAIN` to the existing `block_on` loop before waiting for pipe progress.

**Readiness.** Each installed connection has two separately locked slots,
`Direction<Producer>` and `Direction<Consumer>`.

```rust
struct Direction<E> {
    /// None while borrowed or after close.
    endpoint: Option<E>,
    /// Prevent new borrowers, including while a copy holds the endpoint.
    closed: bool,
    /// The IRQ worker found the endpoint on loan.
    drain_pending: bool,
}
```

Take the endpoint under its slot lock, then unlock before copying.
An empty open slot is busy. Invalidate cached readiness on acquisition.
On release of an open role, restore the endpoint, recheck `readiness()` and notify `Pollee`
of usable `IN` or `OUT` even if no new pipe edge arrived. This wakes callers
that saw a busy direction. Preserve terminal events independently of busy bits.
Queue IRQ work for a worker. If a role is borrowed, record the pending drain
under the same lock. The owner restores the open slot and takes the pending flag
in one critical section, then schedules any deferred drain after unlocking.
Drain `take_events`, refresh readiness and retry if a bound `rearm_irq` returns false.
Publish state before notifying outside locks. Shutdown marks the requested
direction closed immediately and defers endpoint drop until its borrower
returns. Never restore a closed role to service.

On [device removal](../vostd/device-and-queue.md#errors-and-event-flags), take the latched `REMOVED` flag,
stop submission, end socket waits, drain completions, release stale endpoints and unbind the IRQ.
A reattached device has a new generation. On a normal half-close, drain published data
before reporting EOF and keep the reverse direction usable. On reset, end waits on a
terminal pipe event even if both queues are full.

## Backend

Register one proposed backend per attachment. All backends in the same routing
domain share a router. The handle identifies the local side. Verify the
[authenticated caller](../framework/backend-api.md#caller-identity-and-rejection)
before consulting the destination table.

```rust
/// One attachment's access to the shared router.
struct VsockBackend { /* private */ }

impl Backend<VsockProtocol> for VsockBackend {
    /// On the host worker, route SendControl in TX admission order or
    /// park ReceiveEvent in this attachment's RX pool. Check stop_reason
    /// after insertion under the router lock. Never wait for a peer.
    /// Move each request into exactly one pending entry or completion.
    fn handle(&self, request: HostRequest<VsockProtocol>);

    /// Detach stopped receives, reap drained pipes and retry eligible
    /// deliveries. On removal unlink this generation, abort pending
    /// attempts and reset published connections. Release the router lock
    /// before finishing requests, entering gates or notifying peers.
    fn maintain(&self, removed: bool);
}
```

**Handshake state.** The router lock protects each attempt's identity, peer generations, deadline, phase and optional pair of `PipeControl` handles.
Keep one `PairGate` with the attempt through all retries.
Under the lock, move both receives from their pools to one preparation worker and mark the attempt preparing.
No second worker can select it. Recheck the same live attempt before attaching controls.
If the handshake ends during allocation, discard provisional pipes and return live receives.
After staging starts, the gate decides publication. A worker returning from the pair call must never overwrite a concurrent abort or reset.
Retain the attempt until the worker exits, terminal deliveries finish and both published pipes, if any, report `is_drained()`.

Schedule deadline processing independently of queue traffic. An idle peer
may never post another receive. Expiry and maintenance use the same attempt
identity and abort decision.

Cap each queue grant at its configured depth.
The device attachment identity reported by [`HostRequest::caller()`](../framework/backend-api.md#dispatch-and-completion) is authoritative. The backend requires the source CID declared in a `SendControl` message to match the CID configured for that attachment. It then checks the destination address to determine whether the peer exists and whether the sender may access that CID and port.

Authenticate the source and match the live attachment generations under the router lock.
Reject self routes, wildcard wire addresses, inaccessible peers and source mismatches as
`Unreachable`. Only the initiating side sends an offer. Serialize offers in counter order.
For its attachment epoch accept only nonzero counters above the router high-water mark,
allow gaps and advance the mark before forwarding. Reject a wrong epoch or replay as `Stale`.
Check mode support before reserving a flow. Reserve both flow slots, a deadline,
offer storage and one terminal event per peer before returning `ControlSent`.
Return `Busy` on conflict or insufficient credits without forwarding.
Only the matching listener can accept a pending offer, with reversed addresses.
Either peer can reset its own live attempt using its outgoing address order.
Reject an unknown attempt or invalid transition as `Stale`.
The router consumes acceptance locally. Forward an offer or reset with the recipient as destination.

When the peer lacks a posted receive, retain the accepted message within its reserved budget and continue serving other flows.
Never retain one receive while waiting for the other half of a pair.
Service pending terminal events before new offers.

On `ConnectAccept`, recheck the attempt and select `VsockDataMode` from the recorded socket type.

Only termination of the **handshake** (Reset, expiry, removal or permanent setup failure)
calls `attempt.gate.abort()`. Drop the router lock before entering the gate.
A true result prevents publication. If false, reset both pipes via the controls
retained before staging. Canceling one posted RX request leaves the handshake live.
Canceling a TX request affects the request result and cannot undo routing.

Use the initiator's [create_pipe](../framework/backend-api.md#host-pipe-control) twice at the
smaller peer capacity, first outbound and then inbound. Give A the first producer
and second consumer, and B the second producer and first consumer.
Release all first-pipe resources if the second allocation fails.
Install both controls on the attempt before entering the pair operation.

The host backend publishes both `Established` deliveries with [`HostRequest::<VsockProtocol>::try_finish_pair()`](../framework/backend-api.md#paired-publication). The call takes the attempt’s shared publication gate and two pairs, each containing a pending RX request and its reply. The backend first verifies that the two requests came from the two peers in this handshake and both carry `ReceiveEvent`. The backend serializes publication with cancellation of this handshake.

Here `a_rx` and `b_rx` are both `HostRequest<VsockProtocol>`. Both replies are `host::VsockReply::Event(Established { … })` values carrying the same `AttemptId` and the pipe endpoints for their respective side. The `flow` delivered to A points from B to A, and the one delivered to B points from A to B.

```rust
let result = HostRequest::<VsockProtocol>::try_finish_pair(
    &attempt.gate,
    (a_rx, reply_for_a),
    (b_rx, reply_for_b),
);
```

`Ok(())` means both replies and endpoint transfers have been committed. The backend retains both `PipeControl` handles to manage the connection. `Err(error)` returns both requests and both replies, and neither side receives `Established`. The backend uses the returned reason to complete requests invalidated by removal or cancellation. It returns any valid `ReceiveEvent` to the pending receive list and releases undelivered endpoints and control handles.

For `RequestUnavailable` caused solely by receive cancellation, recheck
`stop_reason()` on reinsertion, replenish receives and retry with fresh pipes
and the same open gate before the original deadline.
For removal, permanent transfer failure or invalid pair preconditions, terminate
the handshake. On `GateClosed` follow the existing decision without retry.
On abort discard undelivered offers and order Reset after any in-progress offer.
Keep terminal storage until single-request `finish` succeeds or the recipient
is removed. A canceled receive cannot consume that obligation.

On handshake failure before publication, send `Reset` to surviving waiters.
B's frontend releases its [reservation](#listener-state) on reset or local expiry. After publication, reset both directions through
[`PipeControl`](../framework/backend-api.md#host-pipe-control). The framework discards unread data
and reclaims storage once existing accesses and grants have drained.
