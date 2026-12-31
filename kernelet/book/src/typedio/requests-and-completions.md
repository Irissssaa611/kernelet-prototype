# Request submission and completion

A queue accepts requests without waiting for their I/O to finish and returns completions in publication order. Each **completion** identifies a request and carries its protocol reply or a framework error. Acceptance reserves result storage, so publication does not depend on consuming another result first.

`RequestTag` is the frontend’s `u64` correlation value. `RequestId` privately combines the queue identity and a non-reused request sequence; it grants no memory authority. `SubmitError` owns the rejected request and its `TransferError`.

*Simplified from `typedio/core/src/image/queue.rs` (`Queue`, `RequestTag`, `Completion`). Private fields and method bodies are omitted.*

```rust
pub struct Queue<P: Protocol> { /* private image state */ }
pub struct RequestTag(pub u64);
pub struct Completion<R> {
    pub id: RequestId,
    pub tag: RequestTag,
    pub result: Result<R, RequestError>,
}
impl<P: Protocol> Queue<P> {
    pub fn try_submit(&self, request: P::Request, tag: RequestTag)
        -> Result<RequestId, SubmitError<P::Request>>;
    pub fn try_pop_completion(&self) -> Option<Completion<P::Reply>>;
    pub fn cancel(&self, id: RequestId) -> Result<(), CancelError>;
}
```

The frontend installs its tag-to-request entry before submission because the backend can finish inline. Synchronous rejection removes that entry and recovers the original request. Accepted tags remain reserved through unread completion dispatch, including results saved locally by cancellation. Duplicate outstanding tags are invalid. Abandoning a waiter does not release an accepted BIO or other protocol owner.

Encoding first preflights total buffer count and page limits, then reserves a tag credit and provisional image slots. One service captures metadata, acquires host leases, and commits acceptance before calling the handler. Rejection unwinds provisional resources on both sides. A later backend failure is a completion, never synchronous rejection. Queue IDs are monotonically allocated within the instance; sequences start at one within each queue and fit a positive `i64`. Exhaustion fails instead of wrapping.

A per-queue atomic admission gate stays held through handler return. It is not a spin lock: another submitter receives `EAGAIN` instead of waiting. The host records that contention and publishes `CAPACITY_AVAILABLE` when the gate clears, including the race where it cleared just before the contender registered demand. Accepted handlers therefore enter in sequence order with no framework lock held. A caller must preserve any stronger ordering across rejected attempts itself.

`WouldBlock` also covers occupied request credits or buffer slots. A request exceeding total slot capacity or the per-buffer page limit is permanently `Invalid`. A request credit is reusable after successful completion consumption; a buffer slot is reusable after its return is acknowledged and the image removes its pending frame owner. These are independent limits.

`try_pop_completion` consumes zero or one completion and processes up to 16 buffer returns in the same `POP`. It can release frames while returning `None`. The host checks pending returns during rearm, so `None` is not proof that all cleanup finished. Frame owners are extracted under the image queue lock and dropped after unlocking. Concurrent consumers receive each completion and return at most once.

`cancel` marks a host request record that has not completed; repeating it is idempotent. Completed, consumed, and unknown sequences return `ENOENT`, and an ID from another queue is rejected by the image. A cancellation mark observed before result publication changes that result to `RequestError::Cancelled`. A result that is already published stays unchanged. Cancellation does not stop Linux I/O.

The image wrapper performs a separate `POP` after `CANCEL`, even if cancellation failed. It saves any completion encountered in a local backlog with preallocated pointer slots and boxed records as described under [resource bounds](lifetime-and-resource-bounds.md#resource-bounds), and retains its tag until normal dispatch. This drains returns without losing an unrelated result. `CancelError` aliases `TransportError`, carrying the positive errno.

Dropping an unfinished request or completer publishes `RequestError::BackendDropped`; reply encoding or decoding failure is `RequestError::Transfer`. Closing or cancellation overrides a result published after the mark. Closing also replaces unread endpoint-bearing replies with `Cancelled` and removes their provisional endpoints. Finishing an unsplit request first drops its message. A split completer can finish while another owner retains buffers; [Block’s stronger contract](backend-framework.md#the-backend-request-handle) must be upheld by its adapter.

Cancellation marks the request, and the framework then calls `Backend::cancelled`, as it does after `CLOSE_QUEUE`. A backend that holds requests while it waits for an event, as Vsock holds posted receives, completes the marked ones in that callback. The callback runs without framework locks, must not sleep or allocate, and can race with `handle`; a backend that retains requests checks the mark under the same lock that serializes insertion with the callback. The default implementation does nothing, which suits a backend whose requests always end on their own, as Block’s do.

A request’s host record and credit are released when the frontend pops its completion, as for any other request.

Image metadata uses local virtual-interrupt exclusion and a lock shared across vCPUs. Host completion state uses IRQ-saving locks. Neither side holds a metadata lock through a backend handler or a sleeping service. Image `POP` borrows a reserved record under the state lock and releases that lock before the service; the host serializes poppers independently, snapshots records under its queue-state lock, copies without that lock, and consumes records only after a successful copy. An ABI failure in a queue’s pop or notification operations panics rather than silently reporting an empty queue. A `PipeObserver` instead reports a failed readiness query as a locally closed pipe, a failed event query as no events, and a failed rearm as success, because an endpoint can legitimately disappear under an observer.

Dropping `Queue<P>` stops host acceptance and marks occupied records cancelled. Host owners retain accepted work; closing does not wait for I/O. Unread endpoint replies are retired safely. The image rebinds the host queue to its preallocated cleanup line and marks the existing registry entry closed. Device interrupts and timer ticks each attempt one bounded batch per closed queue. `RETIRE_QUEUE` succeeds only after every request record and slot is free; it then releases the host registry reference, permitting a replacement queue. Live queues remain the frontend’s draining responsibility.

## The image–host service interface

Every operation uses one entry appended to C’s `klet_services` and vOSTD’s `Services`. The shared `KLET_VERSION` stays 0 during prototyping; rebuild the module, image, and host tools together.

*Simplified from `endovisor/kernelet.h` (`klet_services`): the TypedIO entry.*

```c
s64 (*typed_io)(u64 op, u64 a0, u64 a1, u64 a2, u64 a3);
```

The service runs on the carrier’s Linux stack and passes authenticated instance/vCPU identity to `tio_service`. No trait object or closure crosses the image ABI. `typedio/core/src/abi.rs` is the authority for operation numbers, records, limits, and flags. All integers are little-endian. Unused arguments and reserved fields must be zero; results are nonnegative values or negative Linux errno.

The C copy helpers check that each bounded control transfer lies within grant data, an image segment with appropriate write permission, or a retained guest stack. They then perform a fault-safe copy. This checks instance membership as well as fault safety. Buffer descriptors undergo the stronger backed-data-page pinning check; an arbitrary control pointer does not grant a page lease. Pipe-reservation addresses are host-issued authority, not guest-supplied control storage.

| Operation | Number | Arguments after `op` |
|---|---:|---|
| `DISCOVER` | 0 | protocol ID, matching index, `DeviceInfo*`, 0 |
| `GET_CONFIG` | 1 | attachment, output bytes, exact length, 0 |
| `OPEN_QUEUE` | 2 | attachment, ABI `QueueOptions*`, 0, 0 |
| `CLOSE_QUEUE` | 3 | queue, 0, 0, 0 |
| `SUBMIT` | 4 | queue, wire pointer, exact length, tag |
| `POP` | 5 | queue, `PopOut*`, mode, 0 |
| `CANCEL` | 6 | queue, sequence, 0, 0 |
| `BIND_IRQ` | 7 | source, line or `UNBOUND`, 0, 0 |
| `TAKE_EVENTS` | 8 | source, mode, 0, 0 |
| `REARM` | 9 | source, mode, 0, 0 |
| `PIPE_RESERVE` | 10 | endpoint, byte limit, `PipeReservation*`, 0 |
| `PIPE_COMMIT` | 11 | endpoint, token, byte count, 0 |
| `PIPE_REQUEST` | 12 | endpoint, mask, byte threshold, 0 |
| `PIPE_CLOSE` | 13 | endpoint, 0, 0, 0 |
| `RETIRE_QUEUE` | 14 | closed queue, 0, 0, 0 |
| `PIPE_READINESS` | 15 | endpoint, `PipeReadiness*`, 0, 0 |
| `PIPE_CANCEL` | 16 | endpoint, token, 0, 0 |
| `PIPE_COPY` | 17 | endpoint, `PipeCopy*`, 0, 0 |

Discovery returns zero, or `ENOENT` beyond matching attachments. Configuration fetch returns zero after copying the exact stored length. Open returns a positive queue ID; submit returns a positive sequence. Pop returns zero or one completions independently of its return batch. Close, cancel, bind, and successful retire return zero; retire returns `EBUSY` while owned records remain. Rearm returns one if armed and zero if another drain is needed. `EAGAIN` denotes temporary admission pressure, `EINVAL` malformed input or incompatible definitions, `ENOMEM` setup allocation failure, `ENOSPC` exhausted queue/attachment quotas, `EOVERFLOW` exhausted identity space, `ESHUTDOWN` a closed queue or detached instance, `EFAULT` an unowned or faulting control pointer, `EOPNOTSUPP` an unsupported resource transfer, and pipe `EBUSY` an endpoint with an active reservation.

`OPEN_QUEUE` and `SUBMIT` can sleep and require virtual interrupts enabled and no spin locks. `POP` and `CLOSE_QUEUE` serialize through a Linux mutex and may wait for a concurrent bounded pop copy; neither image nor host queue-state spinlocks span that copy. Notification metadata operations use bounded IRQ-safe locking. Pipe metadata operations also do not sleep; `PIPE_COPY` uses the tenant fault-fixup copy and reports faults for image-side resolution after the service returns. Completion publication and buffer return use preallocated records.

Queue IDs stay below bit 62. Endpoint source IDs set bit 62 and occupy a separate monotonic namespace below `i64::MAX`. The low bits select one of 1024 endpoint slots, but lookup compares the full ID and requires successful delivery; stale or provisional IDs cannot access a reused slot. At most 16 endpoints transfer in one reply. `UNBOUND` is `u64::MAX`; valid IRQ line numbers are 0–255.

The fixed control records include `Digests` (24 bytes), `DeviceInfo` (40 bytes), ABI `QueueOptions` (40 bytes), `BufferDescriptor` (24 bytes), and `PopOut` (4192 bytes). ABI queue options add a zero reserved field and the three digests to the public image options. `PopOut` contains sequence, tag, error discriminator, reply length, return count, a more-returns flag, 16 `u32` slot numbers, and up to 4096 reply bytes. Error zero denotes a reply; 1, 2, and 3 denote `Cancelled`, `BackendDropped`, and `Transfer` with no reply bytes. The image pops into a `PopOut` on the heap, because the record is larger than a page and completions are popped from interrupt callbacks and from deep call chains on 32 KiB task stacks. Each queue reserves `depth + 1` such records at opening and recycles them after use, so cancellation and concurrent drains do not allocate new pop records.

`POP` mode 0 copies the whole zero-filled record. Mode 1 copies only the 96-byte header/return area and the live reply bytes, avoiding a 4 KiB copy for small replies. Output storage must still accommodate the full record. Either mode consumes nothing if the copy faults; callers ignore the entire output on error. Successful copying acknowledges returns, frees the result credit, and activates transferred endpoints. The image uses prefix mode and treats a transport failure as fatal.

Queue `TAKE_EVENTS` accepts mode 0: it takes causes and suppresses delivery. Queue `REARM` mode 0 checks for causes, completions, and returns before arming. Mode 1 clears causes and checks records atomically; `Queue::acknowledge_and_rearm` uses this combined acknowledgement after draining. Callers must retry blocked submissions because that mode consumes capacity causes even when it reports more work. Endpoint `TAKE_EVENTS` additionally accepts mode 1, which takes causes and rearms atomically without changing outstanding demand; endpoint `REARM` accepts only mode 0.

`PIPE_REQUEST` remains a source-compatible alias for `PIPE_REQUEST`, operation 12. Pipe reservations return a contiguous host address, length, and non-reused token. `PIPE_CANCEL` releases a matching claim without progress. `PIPE_READINESS` samples byte count, terminal flags, and capacity without reserving storage. `PIPE_REQUEST` requests one notification at a threshold, immediately if already satisfied; concurrent requests coalesce at the minimum threshold. Terminal state remains observable after event consumption. These contracts are detailed in [Byte pipes and reservations](byte-pipes.md).

`PIPE_COPY` combines reservation, direct tenant-memory copy, and commit for at most 1 MiB and one contiguous ring prefix. `PipeCopy` supplies tenant address, length, direction/peek flags, and output byte count, fault code, and commit status. Copy faults commit the successful prefix; no reservation survives the call. An ordinary contiguous socket transfer therefore needs one service and one payload copy per prefix, with no intermediate buffer. Vectored and kernel-buffer transfers retain the separate reservation path. Unlike `POP`, a failed final `PipeCopy` output copy cannot undo already committed payload progress; the trusted image supplies stable call-local output storage.

The boot arguments supply a shared pending-lines record containing four atomic `u64` words in a 64-byte-aligned object. The host publishes a line bit before raising `KLET_VIRQ_LINES`, targeting the last binding/rearming vCPU or another online carrier. vOSTD claims bits while retaining line owners and invokes callbacks through its IRQ entry path. Callback context uses a default `TrapFrame`, not captured hardware registers. `LINES` does not request preemption; scheduler wakeups request it when necessary. [Interrupt delivery](interrupts.md) describes route ownership and draining.
