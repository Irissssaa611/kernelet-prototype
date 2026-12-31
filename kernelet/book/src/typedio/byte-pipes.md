# Byte pipes and reservations

A **byte pipe** carries ordered bytes in one direction, from a move-only `Producer` endpoint to a move-only `Consumer` endpoint. A connection uses two pipes. The host framework’s `create_pipe` returns both endpoints and a `PipeControl`, a host-local handle that can close either role or reset the pipe.

The pipe owns zeroed, fully backed host storage outside every sandbox’s grant. Capacity is a power of two from 4 KiB through 16 MiB. Allocation uses the current host accounting scope; Vsock chooses that scope when accepting a connection. Endpoint and control references retain the storage independently of sandbox mappings. Final release uses the allocator’s embedded deferred-free work record, so dropping the last reference in interrupt context does not call a sleepable free directly.

One interrupt-safe spinlock protects each pipe’s positions, reservations, close/reset state, notification demand, events, and routes. Payload copies run outside that lock. A **reservation** claims one contiguous ring range without changing its published positions. There is at most one producer reservation over free space and one consumer reservation over published bytes. The ranges cannot overlap. Commit publishes or consumes a prefix; the rest remains available. A reservation stops at the ring boundary even when the caller requested more bytes.

The image owns a checked endpoint ID. Endpoint IDs have bit 62 set, are never reused within an instance, and occupy at most 1024 live registry slots. The host checks the full ID and owning instance on every operation. Reply transfer registers endpoints provisionally; they become usable only after a successful `POP`. The image cannot send endpoints back in requests. An active or forgotten reservation prevents transfer.

All pipe operations use the single `typed_io(op, a0, a1, a2, a3)` host service. `typedio/core/src/abi.rs` fixes the operation numbers, layouts, limits, and errors. `PIPE_RESERVE` returns a `PipeReservation` containing an address, length, and monotonically allocated token. The trusted image half constructs a bounded VM view of that retained host range. `PIPE_COMMIT` matches the reservation token and finalizes a prefix; reservation drop uses `PIPE_CANCEL`. No closure crosses the ABI.

Reservation tokens are per-pipe sequence numbers used to reject stale finalization; they are not secrets. Authority comes from the instance’s endpoint table, and the host bounds commits by the recorded reservation length.

*Simplified from `typedio/core/src/image/endpoint.rs`.*

```rust
impl Producer {
    pub fn try_reserve(&mut self, limit: usize)
        -> Result<ProducerReservation<'_>, TransportError>;
}
impl Consumer {
    pub fn try_reserve(&mut self, limit: usize)
        -> Result<Option<ConsumerReservation<'_>>, TransportError>;
}
impl ProducerReservation<'_> {
    pub fn produce(&mut self, src: &mut VmReader)
        -> Result<usize, (Error, usize)>;
    pub fn commit(self, bytes: usize) -> Result<(), TransportError>;
}
impl ConsumerReservation<'_> {
    pub fn consume(&mut self, dst: &mut VmWriter)
        -> Result<usize, (Error, usize)>;
    pub fn commit(self, bytes: usize) -> Result<(), TransportError>;
}
```

`TransportError` contains a Linux errno; `Error` is vOSTD’s memory-access error. A zero reservation limit yields `EINVAL`; a reserved role yields `EBUSY`; a full producer or empty open consumer yields `EAGAIN`. An empty consumer whose producer has closed returns `Ok(None)`, meaning end-of-file (EOF). Reset yields `ECONNRESET` before checking closure; a closed local role or a producer whose consumer has closed yields `EPIPE`. Reservation does not wait for readiness, although a later application-memory copy can fault.

The reservation borrows its endpoint mutably. The host also checks exclusivity, because safe code can forget a reservation. Forgetting one keeps the role busy and the allocation retained. It does not let another owner reuse the claimed range. Copy methods advance a local progress cursor; image callbacks measure actual VM-cursor movement rather than trusting the closure’s returned count. Safe commit rejects a count beyond that progress, and the host independently rejects a count beyond the reserved length.

## Copying to and from application memory

Asterinas’s `MultiRead` and `MultiWrite` traits describe application-memory ranges. Their kernelet-only `read_pipe` and `write_pipe` methods select the appropriate transfer path without making the TypedIO core depend on kernel-local traits.

For a single user-memory range, `Producer::produce` or `Consumer::consume` uses `PIPE_COPY`: reserve, copy directly between tenant memory and pipe storage, and commit in one service call. Each call handles at most 1 MiB and one contiguous ring prefix. The host returns the copied count, a copy-fault code, and a separate commit status. No reservation survives the call. This removes separate reserve and commit calls and repeated tenant-access entries from the common socket path while retaining one payload copy at each endpoint.

A copy fault commits the successfully copied prefix. The image then resolves the tenant fault through vOSTD and continues with the rest of the range. If the fault cannot be resolved, it returns the bytes moved so far, or `EFAULT` when there are none. A peek releases no bytes, so it stops after its first copied prefix. Fault handling starts after finalization, so it cannot strand a reservation. Producer progress counts as sent only after successful publication. The guest user-memory consumer reports a copied prefix even if concurrent closure or reset rejects commit: the application’s destination has already changed, and the terminal state prevents an ordinary consuming retry from duplicating that prefix.

Vectored I/O reserves once and uses the callback forms below to copy across vectors into the bounded VM view, then commits the copied prefix. Kernel-memory views also use reservations. These paths retain separate reserve/commit calls and any tenant-access calls made by VM copying. They perform no intermediate payload copy.

*Simplified from `typedio/core/src/image/endpoint.rs`. `Infallible` describes access to retained pipe storage; application-memory access can still fault.*

```rust
impl ProducerReservation<'_> {
    pub fn produce_with<F>(&mut self, transfer: F) -> Result<usize, (Error, usize)>
    where
        F: for<'a> FnOnce(&mut VmWriter<'a, Infallible>)
            -> Result<usize, (Error, usize)>;
}
impl ConsumerReservation<'_> {
    pub fn consume_with<F>(&mut self, transfer: F) -> Result<usize, (Error, usize)>
    where
        F: for<'a> FnOnce(&mut VmReader<'a, Infallible>)
            -> Result<usize, (Error, usize)>;
}
```

The callback cannot retain its view beyond the borrow. Guest vectored reads return an already copied prefix despite commit failure, as the combined user-memory path does. Zero-length socket I/O returns zero without reserving. Peeking copies a consumer prefix but commits zero; it stops at the contiguous boundary. Reserving again after a zero commit starts at the same unread byte, so peeking cannot use the normal wraparound loop.

Host endpoints call the pipe directly. Their reservation methods `produce_from_user` and `consume_to_user` use Linux user-copy helpers and report partial progress. A host notifier wakes Linux wait queues without guest IRQ dispatch. Publication captures a retained notifier under the pipe lock and calls it after unlocking. At most one callback per role is collected in fixed storage, with no allocation or extra lock. Notifiers must remain bounded and non-sleeping because publication may run in interrupt context; they must not reenter a direction or router mutex still held by their caller.

**Current limitation.** Host reads and the image’s kernel-memory fallback propagate commit failure even after copying bytes, unlike guest user-memory reads. `PIPE_COPY` also commits before copying its result record back; a fault writing that record does not undo the transfer. Safe image wrappers use live call-local records, but the raw service does not provide retryable output-copy failure. These differences are recorded under [Pipe finalization and readiness](open-questions.md#pipe-finalization-and-readiness).

## Closing a pipe

`PipeControl` remains with the backend when endpoints move into replies. It has no `Message` implementation. Its close and reset methods change logical state without waiting for an in-progress copy; the reservation retains the allocation until that access ends.

*Simplified from `typedio/core/src/host/pipe.rs`.*

```rust
impl PipeControl {
    pub fn close_producer(&self);
    pub fn close_consumer(&self);
    pub fn reset(&self);
}
```

| Transition | Effect |
|---|---|
| Close producer | Reject new production and later producer commits; published bytes drain to EOF |
| Close consumer | Reject new consumer reservations, consumer commits, and producer publication |
| Reset | Reject both roles’ reservations and commits; discard queued bytes logically |
| Cancel reservation | Release the claim without advancing either position, even after close/reset |

Transitions and commit serialize under the pipe lock. Repeated close or reset is harmless. A matching commit token releases its claim even when finalization fails: an excessive count yields `EINVAL`, then reset takes precedence over closure. An incorrect token leaves the active claim untouched. The image must stop accessing a reserved range before commit or cancel.

`PIPE_CLOSE` both closes and retires the image role, rejecting an active reservation with `EBUSY`. Endpoint drop normally closes the role; if a forgotten reservation prevents closure, drop unbinds notifications and leaves host reclamation to instance teardown. Successful transfer relinquishes the host endpoint without closing the delivered role. Dropping `PipeControl` only releases that handle.

Vsock closes its receiving role before its sending role on both guest and host socket close. A peer that observes EOF then already gets `EPIPE` for its own writes. The sending pipe’s published data remains drainable; ordinary close is not reset.

After a dead instance’s carriers stop, the host revokes its endpoint records and cancels their abandoned reservations without invoking image destructors. Other endpoints, control handles, and host copies retain their own storage references. No pipe metadata lock spans guest execution, so stopping a carrier cannot abandon such a lock.

## Notifications and readiness

**Readiness** is current state; an **event** is a latched reason to inspect that state. `PIPE_DATA_AVAILABLE` and `PIPE_SPACE_AVAILABLE` are ordinary causes for consumers and producers respectively. `PIPE_PEER_CLOSED`, `PIPE_LOCAL_CLOSED`, and `PIPE_RESET` are terminal causes. Consuming events never clears the underlying closure, reset, or EOF state.

*Unchanged from `typedio/core/src/abi.rs`.*

```rust
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct PipeReadiness {
    /// Free bytes for producer, published bytes for consumer (zero after reset).
    pub bytes: u64,
    /// The `READY_PEER_CLOSED`, `READY_RESET` and `READY_LOCAL_CLOSED` bits.
    pub flags: u32,
    /// Fixed ring capacity in bytes (4 KiB through 16 MiB).
    pub capacity: u32,
}
```

`PIPE_READINESS` takes this snapshot under the pipe lock without reserving bytes, changing positions, or latching events. Counts describe storage, not permission to bypass another reservation. EOF remains readable after the producer closes, even when another caller has consumed the close event.

<div class="background">

**I/O: readiness and polling.** `poll` and `epoll` register an application’s interest in readable or writable state without transferring bytes. Busy polling instead repeatedly attempts I/O while consuming CPU time. A readiness indication is advisory: another caller can consume the available bytes before the awakened application runs.

</div>

Ordinary notifications are demand-driven. After an unsuccessful attempt, a caller requests one event with `PIPE_REQUEST(endpoint, mask, threshold, 0)`. The mask contains only that role’s ordinary cause, and the byte threshold is from 1 through capacity. A reader requests one byte. A blocked writer requests the smaller of its remaining write size and half the pipe capacity, with a minimum of one byte. Waiting for a useful amount of space avoids waking a large writer merely to send a few bytes. A caller may also request an event after an attempt that made only partial progress; [Vsock](vsock.md#data-path-and-waiting-policy) does so for sockets that have been polled, because an application that polls in edge-triggered mode expects an event after a short read or write.

Registration, readiness sampling, and arming delivery happen under the publication lock. If unreserved data or space already meets the threshold, registration immediately publishes the event and consumes the request. Otherwise a later commit or reservation release satisfies it. Concurrent requests coalesce at the minimum threshold, so one waiter cannot postpone another. A zero mask and threshold cancel demand without erasing latched events. Close and reset retire ordinary demand and publish terminal causes unconditionally; a later request samples terminal state again.

Successful transfers with no outstanding demand produce no ordinary event. A reservation release checks demand for its own role, including after cancellation or zero commit, so a caller blocked by reservation contention can wake. The release itself is not a readiness edge. This replaced always-armed interests, which caused an interrupt per message and dominated small-message cost; [Performance results](performance-results.md) records the measurement.

Binding starts with delivery suppressed. `TAKE_EVENTS` mode 0 takes causes and suppresses delivery; endpoint mode 1 takes causes and rearms atomically without changing demand. `REARM` tests latched causes, never the continuously ready level. The guest connection callback uses the combined take/rearm operation on each endpoint and notifies its polling object directly. It does not copy payload, re-request ordinary events, or schedule a data-path worker.

Guest blocking I/O registers its waiter before requesting an event and releases direction locks before sleeping. Poll registers first, samples both endpoints, and requests a one-byte event only for an unready direction. Host polling follows the same rule; host blocking I/O snapshots its wake sequence before requesting and sleeps only if that sequence has not changed. Both orders close the race between failed I/O and a concurrent peer making progress. [TypedIO Vsock](vsock.md#data-path-and-waiting-policy) describes the bounded spinning that precedes sleep.
