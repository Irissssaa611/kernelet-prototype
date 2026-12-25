# Request submission and completion

A device queue must handle many requests without making the frontend wait for them in submission order. `Queue::try_submit` accepts a request and a frontend-chosen `RequestTag`; `try_pop_completion` returns whichever completed operation is next available. A completion identifies its request and carries either the protocol reply or a framework error. Each accepted request reserves completion space, so publication never depends on the frontend consuming another result first.

*Proposed queue APIs. `RequestId` is an opaque framework identity containing the queue generation and a non-reused request sequence; `RequestTag` is a correlation value, not memory authority.*

```rust
/// A bounded request/completion queue for one device attachment.
/// Created by `Device::open_queue`; its protocol and attachment are fixed.
pub struct Queue<P: Protocol> { /* private queue and attachment state */ }

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RequestTag(pub u64);

pub struct Completion<R> {
    pub id: RequestId,
    pub tag: RequestTag,
    pub result: Result<R, RequestError>,
}

impl<P: Protocol> Queue<P> {
    /// Accepts an owned request, or returns it intact on rejection.
    /// Does not sleep or allocate; a full queue returns `WouldBlock`.
    pub fn try_submit(&self, request: P::Request, tag: RequestTag)
        -> Result<RequestId, SubmitError<P::Request>>;

    /// Removes one available completion, regardless of submission order.
    /// Returns `None` when no completion is currently available.
    /// Also releases the buffers that the backend has returned so far.
    pub fn try_pop_completion(&self) -> Option<Completion<P::Reply>>;

    /// Requests cancellation without establishing that buffer access has ended.
    /// Also releases the buffers that the backend has returned so far.
    pub fn cancel(&self, id: RequestId) -> Result<(), CancelError>;
}
```

The frontend installs its tag-to-request entry **before** calling `try_submit`, because completion can arrive before submission returns. A tag must be unique among that queue’s accepted requests and unread completions; the framework rejects duplicates. The driver also keeps its local slot reserved until it has dispatched the completion. The returned `RequestId` supports cancellation; it need not be installed before matching a completion, because the frontend already knows the tag.

If requests A, B, and C finish in the order C, A, B, draining returns C, A, B and the driver completes each corresponding local request immediately. One interrupt can cover all three. The [service loop](interrupts.md#draining-and-re-enabling-notifications) dispatches results to individual callers or a batch without waiting on a particular request.

The queue carries a second kind of record from the host to the kernelet: the return record of a [kernelet buffer](kernelet-buffers.md) that the backend has dropped. A frontend never receives a return record. Instead, `try_pop_completion` and `cancel` also process the return records that the host has published so far: for each one, vOSTD drops the pending reference and frees the buffer’s slot. These two calls are where a driver already attends to its queue, so release needs neither a further call nor a context of its own. vOSTD serializes the processing, so the two calls may run concurrently. The queue promises no order between a release and a completion: a reply can reach the driver before the release of a buffer that the backend returned just before it replied. This is harmless. Host access ended when the backend dropped the buffer, and the release only frees the slot and the kernelet’s extra reference.

A return sets the [`BUFFER_RETURNED` event](interrupts.md#binding-a-queue-to-an-irq-line) and signals the IRQ line as a completion does. The service loop then runs, and its first `try_pop_completion` releases the buffer even when no completion is available. When a backend returns buffers and finishes their request in quick succession, the notifications usually coalesce into one interrupt. This is not guaranteed: the frontend may process a return and rearm before the reply is published. Return records and the interrupts that they add are a cost of this design, to be measured as [costs and validation](performance-and-validation.md#costs-and-validation) describes.

An accepted request completes at most once. It completes when the backend supplies a result, which includes requests that fail because of cancellation. A faulty backend that leaks an `AcceptedRequest` or a `Completer` leaves the request outstanding and charged. Completion does not wait for the request’s buffers: a buffer that the backend still holds stays retained until the backend returns it. Rejection produces no completion and returns the unaccepted request. Dropping a queue handle or forgetting a request ID does not cancel accepted work or release its buffers; trusted records retain the resources independently.

Submission copies bounded metadata and retains prepared DMA objects in preallocated slots. Resource-transfer failure rolls back provisional ownership before rejection. Queue capacity, buffer slots, and completion records are reserved before acceptance; a full queue returns `WouldBlock`. A buffer’s slot stays occupied until the buffer is released, which can be after its request has completed. DMA allocation or mapping, queue opening, and large control-message preparation occur outside this path, because they allocate.
