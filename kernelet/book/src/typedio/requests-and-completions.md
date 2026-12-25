# Request submission and completion

A queue accepts requests without waiting for their I/O to finish and returns completions in publication order. Each **completion** identifies a request and carries either its protocol reply or a framework error. Acceptance reserves result storage, so publication does not depend on the frontend consuming another result first.

*Proposed queue APIs. `RequestTag` is a frontend correlation value. `RequestId` is an opaque queue identity and non-reused request sequence; it is not memory authority. `SubmitError` owns the rejected request.*

```rust
pub struct Queue<P: Protocol> { /* private image state */ }

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct RequestTag(pub u64);

pub struct Completion<R> {
    pub id: RequestId,
    pub tag: RequestTag,
    pub result: Result<R, RequestError>,
}

impl<P: Protocol> Queue<P> {
    /// Borrows the request for encoding; returns it intact on rejection.
    /// May sleep in the host handler, but does not wait for I/O completion.
    pub fn try_submit(&self, request: P::Request, tag: RequestTag)
        -> Result<RequestId, SubmitError<P::Request>>;

    /// Removes at most one completion and processes a bounded return batch.
    pub fn try_pop_completion(&self) -> Option<Completion<P::Reply>>;

    /// Records a best-effort cancellation and processes a bounded return batch.
    pub fn cancel(&self, id: RequestId) -> Result<(), CancelError>;
}
```

The frontend installs its tag-to-request entry before calling `try_submit`, because the backend can finish inline. On synchronous rejection it removes the provisional entry and recovers the original request. Accepted tags must remain unambiguous through unread completion dispatch; duplicate outstanding tags are rejected. A frontend must not release its pending BIO merely because its waiting task abandons a result.

Encoding borrows the original value and reserves provisional buffer slots. One host service captures and validates the wire form, acquires page leases and commits acceptance before calling the handler inline. Rejection rolls back all provisional ownership. An accepted request is never returned as a rejection because its backend later fails. The returned request sequence fits the nonnegative service result; exhaustion must fail permanently rather than reuse a live or stale identity. Exact queue-handle and generation packing remains part of the shared ABI definition.

`WouldBlock` means that reserved request credits or buffer slots are temporarily occupied. A request exceeding the queue’s total slots, page limit or wire bound is permanently invalid. A completion credit becomes reusable when its completion is consumed or safely discarded on close. A buffer slot becomes reusable only when its return is processed, even if the request credit was released earlier.

`try_pop_completion` also handles buffer returns when no completion exists. One host `POP` returns zero or one completion, up to 16 slot numbers and a flag indicating more returns. The image drops the corresponding pending frame references before returning. A remaining-return flag must keep queue service pending; `None` is not proof that cleanup is finished. Each drain has a bounded page-release cost determined by 16 slots and `max_buffer_pages`.

`cancel` records cancellation if the request is still outstanding; success means that the request was marked, not that I/O stopped. Repeated cancellation of an outstanding request is idempotent. A completed, consumed or unknown request yields `ENOENT`. The backend observes the mark through `is_cancelled`; it can stop unstarted work, but submitted I/O retains its buffers until the adapter proves access has ended. Cancellation racing retirement cannot publish a second result. The image wrapper also drains a bounded return batch, using `POP` if necessary without losing a completion encountered during that drain.

`RequestError::BackendDropped` is the result of dropping an unfinished request or completer. `RequestError::ReplyTransfer` reports failure to encode a reply. `RequestError::Cancelled` reports retirement after cancellation or queue closure as applicable. Generic completion is independent of buffer return. The Block backend must uphold its stronger access-before-completion rule on error paths too; the [backend chapter](backend-framework.md#the-backend-request-handle) identifies the remaining drop-path limitation.

A return latches `BUFFER_RETURNED` and triggers the same notification route as a completion. Publication order does not force image release order: a completion may reach the frontend before an earlier return has freed its image slot. For a protocol requiring return before completion, the result proves host access ended, not that all local slot capacity has already been restored. The [drain and rearm loop](interrupts.md#draining-and-re-enabling-notifications) handles returns independently of replies.

`Queue<P>` must be `Send + Sync` for supported protocols, with concurrent completion consumers each receiving a result at most once. Queue methods must support concurrent callers without duplicating completions or slot release. Image slot bookkeeping shared with IRQ dispatch requires local virtual-interrupt exclusion and synchronization across vCPUs. Extract returned segment owners under that lock and drop them after unlocking. Host state reachable from completion callbacks uses hardware-interrupt-safe locks. Neither side holds its metadata lock across a backend call, a payload copy or a sleeping service. Per-queue submission serialization must preserve handler invocation order even when several vCPUs submit; its implementation cannot depend on holding a spin lock through the handler.

Closing the last frontend handle stops acceptance and marks outstanding work cancelled. Backends still own their accepted requests and leases until they finish or drop them. Unread results are disposed of with their resources. If image slots remain occupied, the image half retains the slot table on its global closed-queue list and drains returns from vOSTD’s IRQ path. Live queues are drained only by their normal queue APIs. Host records remain alive while requests, leases, service calls or delivery operations reference them; closing does not wait for I/O.

## The image–host service interface

TypedIO adds one function at the end of `struct klet_services` in `endovisor/kernelet.h` and its Rust counterpart in `vostd/src/abi.rs`. The shared `KLET_VERSION` stays `0` during prototyping. Rebuild both sides and host tools together after changes.

*Proposed service-table entry. Operations and record definitions belong to one shared ABI definition used by both halves.*

```c
s64 (*typed_io)(u64 op, u64 a0, u64 a1, u64 a2, u64 a3);
```

The service stub switches to the carrier’s Linux stack and enters `klet_svc_body`, which calls the Rust host dispatcher with the authenticated instance and vCPU. No Rust trait object or closure crosses this boundary. All pointer arguments denote image-call storage retained for the synchronous call; the host validates identifiers and lengths and performs bounded copies. It must reject addresses outside permitted instance mappings or use appropriate fault-safe copy helpers without granting authority through arbitrary pointers. A copy failure cannot leave a partially accepted request.

The table specifies the operation contract. “May sleep” describes host execution, not waiting for I/O completion. Calls that may sleep require virtual interrupts enabled. Non-sleeping operations cannot allocate; publication and notification use preallocated records.

| Operation | Arguments | Result | May sleep |
|---|---|---|---|
| `DISCOVER` | Protocol ID, index, output `DeviceInfo` | `0`; `-ENOENT` past the last match | No |
| `GET_CONFIG` | Attachment, output buffer, length | Stored configuration wire or error | No |
| `OPEN_QUEUE` | Attachment, input `QueueOptions` | Nonnegative queue ID or negative errno | Yes |
| `CLOSE_QUEUE` | Queue ID | Stop acceptance; cancel on backend retirement | No |
| `SUBMIT` | Queue ID, wire pointer, wire length, tag | Nonnegative sequence; `-EAGAIN` for capacity; other negative errno for rejection | Yes |
| `POP` | Queue ID, output `PopOut` | `0` or `1` completions, plus up to 16 returns and a more-returns flag | No |
| `CANCEL` | Queue ID, request ID | `0` if marked; `-ENOENT` otherwise | No |
| `BIND_IRQ` | Source ID, line identity | Establish notification binding or error | No |
| `TAKE_EVENTS` | Source ID | Take latched event flags | No |
| `REARM` | Source ID | Armed, or retry because work remains | No |
| `PIPE_RESERVE` | Endpoint ID, requested extent and output record | Host range and length, or unavailable/error | No |
| `PIPE_COMMIT` | Endpoint ID, reservation identity, byte count | Publish progress or terminal error | No |
| `PIPE_SET_INTEREST` | Endpoint ID, interest mask | Update notification interest or error | No |
| `PIPE_CLOSE` | Endpoint ID | End the endpoint role | No |

`DeviceInfo` contains `attachment: u32`, `abi_version: u32`, three `u64` digests and `config_len: u32`. `QueueOptions` contains the three `u32` capacities and the three digests described in [discovery](discovery-and-configuration.md). `PopOut` must contain a completion-present indication, request identity, `u64` tag, a validated result discriminator, bounded reply wire bytes, a return count, 16 `u32` slot numbers and a more-returns flag. The whole output is framework-owned until copied into call-local image storage. Fields containing reply resources require the same ownership transaction as other transfers.

Operation numbers, `ProtocolId` width, handle/generation encoding, result discriminants, record padding/alignment and the pipe suboperation records are not yet fixed. They must be defined once in the shared ABI before independently compiling the two halves. The pipe service definition must also expose the side-effect-free readiness snapshot used by socket polling; no operation encoding for that query is assigned above. The implementation must also settle failure during output copy: it must preserve a completion for retry or dispose of it and its resources under an explicit terminal-error rule. The simple `Option<Completion<_>>` wrapper cannot silently turn a transport error into an empty queue. These are interface gaps, not permission to consume ownership on a failed copy.

`SUBMIT` runs the backend handler before returning and may take sleeping locks or start Linux I/O. Its framework bookkeeping uses reserved storage, but this does not make the complete call non-sleeping. `CLOSE_QUEUE`, completion publication and buffer return must defer any sleepable final destruction using resources whose availability does not depend on a full request queue. The exact final-destruction arrangement remains to be supplied by the host implementation.

IRQ sources are queues and pipe endpoints. The proposed line dispatcher has 256 instance-local lines and a shared pending bitmap of four atomic `u64` words passed in the boot arguments. Publication records the line bit before raising `KLET_VIRQ_LINES` on the vCPU that last bound or rearmed that source, falling back to an online vCPU. vOSTD exchanges the pending words with zero and invokes line callbacks through its IRQ entry path. Source event flags remain latched independently; `REARM` checks them under the same host synchronization as publication. [Interrupt delivery](interrupts.md) supplies the drain/rearm contract, and [byte pipes](byte-pipes.md) supplies reservation and interest semantics.
