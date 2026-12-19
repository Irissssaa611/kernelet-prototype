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

In `stream/mod.rs`, connect `start_connect` to offer submission.
Let `check_connect` report success and `try_accept` return a child only after local endpoint installation.
Route `try_send` and `try_recv` through the installed [byte pipes](../vostd/byte-pipe.md).

Use [`discover::<VsockProtocol>()`](../vostd/device-and-queue.md#discovery) and
read the local CID and queue limits from `Device::config()`.
Open both [queues](../vostd/device-and-queue.md#opening-a-queue) before publishing the local port table.
Use each queue's granted `depth()`. Closing either queue removes the attachment.
If the second open fails, retain the first handle for a retry or tear down the attachment.
Keep receives posted independently of application calls.

Before [submitting](../vostd/device-and-queue.md#submission-and-completion) either
`SendControl` or `ReceiveEvent`, record the operation under its [request tag](../vostd/device-and-queue.md#request-identities-and-results).
A completion can arrive before submission returns.

| Completion | What the frontend learns |
|---|---|
| A sends an offer with TX tag 42 and receives `ControlSent` | The router accepted the offer. Tag 42 retires the TX request. The socket is still waiting unless RX already resolved the attempt. |
| B receives `Event(Control(msg))` | B's own RX tag identifies a posted receive. The destination selects a local listener. B can see the offer before A drains TX. |
| A receives `Established` | The RX tag identifies the receive. The event's `AttemptId` identifies the owner of the endpoints. |

After popping any RX result, including a canceled receive, replenish the pool while the device is live and the driver is running. Use one serialized RX drain in publication order. Repost before potentially blocking socket work.

Failures can occur at three stages. If `try_submit()` rejects the request, the frontend handles the [`SubmitError`](../vostd/device-and-queue.md#errors-and-event-flags) and removes its provisional record for the submission. After admission, `Ok(ControlRejected(reason))` reports a router refusal. An outer `Err(RequestError)` reports framework failure. Canceling a TX request cannot retract a forwarded control. Send `Reset` with the original attempt ID when abandoning a handshake. If the handshake fails after a `ConnectOffer` receives `ControlSent`, the backend sends `Reset` on RX to each side that is still waiting or holds reserved resources. See [`Queue::cancel()`](../vostd/device-and-queue.md#submission-and-completion) for canceling a queue request. The backend records handshake cancellation in the connection attempt's state.

Apply the [backlog and deadline rules](../../design/proposals/2026-12-18-typed-io-vsock.md#connection-establishment).
Map `Unreachable`, `Busy`, `Stale` and `Unsupported` to `EHOSTUNREACH`, `EAGAIN`,
`ECONNREFUSED` and `EOPNOTSUPP` for an active connect.
Install pending state before TX submission. RX may establish or terminate the
attempt before the TX completion is drained. A late TX result never recreates
pending state or releases a ready child. On ambiguous TX failure for a still
pending handshake, fail locally and retain a Reset ahead of new offers across
TX pressure.

Return `ConnectAccept` only when the socket type matches and a backlog slot is available.
Otherwise send Reset, including when no listener matches.
An incoming `Established` must match a live local attempt. Release stale deliveries.

After commit, importing an endpoint is infallible. Local socket installation can
still fail, for example on IRQ quota exhaustion. Unbind any partial routes,
drop both endpoints, release the matching pending slot, fail the local operation
and queue Reset. Never report local success before both directions are usable.
A peer may already have completed connect and must then observe reset.

On [device removal](../vostd/device-and-queue.md#errors-and-event-flags), take the latched `REMOVED` flag,
stop submission, end socket waits, drain completions, release stale endpoints and unbind the IRQ.
A reattached device has a new generation. On a normal half-close, drain published data
before reporting EOF and keep the reverse direction usable. On reset, end waits on a
terminal pipe event even if both queues are full.

## Backend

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

On handshake failure before publication, release the listener's reservation and
notify waiting peers. After publication, reset both directions through
[`PipeControl`](../framework/backend-api.md#host-pipe-control). The framework discards unread data
and reclaims storage once existing accesses and grants have drained.
