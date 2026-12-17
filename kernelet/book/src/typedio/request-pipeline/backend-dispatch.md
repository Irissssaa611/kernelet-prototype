# Backend Dispatch

After the host framework admits a request, it dispatches it to a registered
backend handler running on a host worker thread.
This document describes how backends are registered, how they receive
requests, and how they publish results.

## Registration

Before a kernelet starts, the host registers a backend for each device
attachment.
The registration binds the attachment's protocol and configuration to a
handler — an implementation of the `Backend` trait for that protocol.

```rust
pub trait Backend<P: Protocol>: Send + Sync {
    fn handle(&self, request: HostRequest<P>);
}
```

The protocol parameter `P` determines the generated Host request and reply
types. For example, `HostRequest<BlockProtocol>` gives the backend a
`host::BlockRequest` and accepts a `host::BlockReply`.

Registration returns a handle retained by the host setup code.
The framework uses this handle to dispatch requests.
If the registration is dropped or the attachment is reconfigured, the
framework stops dispatching to that handler and drains the remaining
in-flight requests through the teardown path.

## Handler execution

Handlers run on bounded Linux workqueues after the framework releases its
service locks.
This is deliberate: the **carrier** — the Linux task running a kernelet
vCPU — must not be blocked waiting for backend execution.
The framework queues the request and returns; the carrier resumes kernelet
execution.

A handler's `handle` method is called once per accepted request.
The handler receives an owned `HostRequest<P>` and can:

- **Complete the request synchronously** by calling `finish` or
  `finish_error` within `handle`.
- **Pass the request to an asynchronous adapter** (such as `BlockTarget` or
  a Vsock router) and return from `handle` without completing it.
- **Queue the request for later processing** (such as a sequencer that
  reorders operations before submission).

A handler must not wait for the frontend to make progress —
it cannot block on a frontend-side lock, sleep awaiting a frontend action,
or assume the kernelet is still running.
If the kernelet has died, the handler receives requests that were admitted
before death was detected; it must still terminate them eventually.

## The `HostRequest` handle

`HostRequest<P>` is the framework object that owns an accepted operation
and its right to produce exactly one completion.

```rust
pub struct HostRequest<P: Protocol> { /* private message and framework record */ }

impl<P: Protocol> HostRequest<P> {
    /// Returns the identity established by the framework during admission.
    pub fn caller(&self) -> Caller;

    /// Borrows the captured message and its bounded host resource handles.
    pub fn message(&self) -> &HostRequestOf<P>;
}
```

`caller()` returns the authenticated identity of the submitting kernelet
instance and attachment.
The backend uses this for authorization: a vsock backend checks that
the source CID belongs to the caller, a block backend verifies that
the sector range is within the caller's attachment.

`message()` borrows the host-local request value.
Buffer fields are `HostBuffer` handles — not DMA owners, not raw pointers,
not Rust slices.
The backend inspects the operation, applies protocol logic, and decides
how to proceed.

## Completing a request

These methods publish a single result and consume the `HostRequest`:

```rust
impl<P: Protocol> HostRequest<P> {
    /// Publishes a successful result carrying the protocol reply.
    pub fn finish(self, reply: HostReplyOf<P>);

    /// Publishes a framework-level error.
    pub fn finish_error(self, error: RequestError);
}
```

A `HostRequest` cannot be cloned and cannot be completed twice.
The framework publishes the completion only after all registered buffer
accesses have ended — not when `finish` is called, if asynchronous I/O
is still in flight.

To publish two completions at the same commit point, a backend uses
[`HostRequest::try_finish_pair`](../interface-spec/backend-api.md#hostrequesttry_finish_pair).
It supplies both request handles and both replies. A failed call returns all
four values to the caller.

**Dropping without completing.**
If a backend drops a `HostRequest` before passing it to an asynchronous
adapter, the framework publishes an error completion.
This counts as the single completion for that request.
If a backend passes the request to an adapter and then drops its own
reference, the adapter still owns the completion right.
Forgetting a `HostRequest` entirely keeps it charged against outstanding
work but cannot release storage beneath active I/O —
the same lifetime rules apply regardless of handle state.

## Example: block backend handler

The block backend demonstrates the simplest pattern — hand the request
to a sequencer and return:

```rust
struct BlockBackend {
    sequencer: BlockSequencer,
}

impl Backend<BlockProtocol> for BlockBackend {
    fn handle(&self, request: HostRequest<BlockProtocol>) {
        self.sequencer.enqueue(request);
    }
}
```

The sequencer applies block-ordering policy:
- A regular read or write proceeds to the `BlockTarget` when ready.
- A `Flush` waits for all earlier writes and their final statuses to
  complete, submits the device flush, and completes only after that flush.
- Later writes are held until the flush barrier completes.

The sequencer owns the request until it submits it or completes it with
an error.
If `BlockTarget::submit` succeeds, the target consumes the request into
an outstanding-I/O record.
If it fails before taking ownership, it returns the intact request and
the sequencer calls `finish_error`.

## What does not belong here

- How the queue accepts and drains requests from the frontend side:
  [Queue: submission and completion](queue-submission.md).
- How interrupts notify the frontend of completed work:
  [Interrupts and draining](irq-and-draining.md).
- Exact signatures, error variants, and the `Caller` type definition:
[Interface specifications](../interface-spec/README.md).
