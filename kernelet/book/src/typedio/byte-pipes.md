# Byte pipes and reservations

A **byte pipe** carries ordered bytes in one direction, from a move-only `Producer` endpoint to a move-only `Consumer` endpoint. A connection uses two pipes. The host framework creates each pipe for a safe backend and returns both endpoints and a `PipeControl`, the host-local authority to close that pipe.

Pipe storage is a zeroed, fully backed host allocation of the `vmalloc` class, outside every sandbox’s grant. Its capacity is a power of two and is charged before creation succeeds. Transferring an endpoint preserves the pipe’s published bytes; assigning storage to a new pipe requires zeroing it. Neither balloon reclaim nor sandbox teardown removes this allocation’s mapping.

A host record owns the storage and contains the head and tail positions, active reservations, endpoint ownership, close/reset state, interest masks, latched events, and each endpoint’s IRQ binding or host notifier. One per-pipe interrupt-safe spinlock protects this metadata. Payload copies run outside the lock. Endpoint and reservation records keep the allocation and its mapping alive until all access has ended.

A **reservation** claims a contiguous range for one transfer. There is at most one active producer reservation and one active consumer reservation. A producer reservation covers free storage and does not advance the published tail; a consumer reservation covers published bytes and does not advance the released head. These ranges cannot overlap. Commit advances the corresponding position by a prefix; unused capacity or unread bytes remain available. Ring positions wrap at the capacity boundary, so one reservation can be shorter than the requested limit.

The image endpoint is a checked endpoint identifier. `try_reserve` calls the proposed `PIPE_RESERVE` host service, which validates the caller’s role and returns a host address and contiguous length. The trusted image half constructs a bounded `VmReader` or `VmWriter` over that host range with vOSTD’s kernel-memory constructors. `produce`, `consume`, and their callback forms copy locally; their closures never cross the ABI. `commit` calls `PIPE_COMMIT`. Reservation drop also finalizes through the host, cancelling uncommitted progress. Interest changes and closure use `PIPE_SET_INTEREST` and `PIPE_CLOSE`; binding, taking events, and rearming use the common notification services. Readiness also requires a host query because the authoritative state is host-owned. The exact reservation/result layouts and readiness operation encoding remain [ABI requirements](open-questions.md#service-and-pipe-abi-details).

Host endpoints perform these metadata operations by direct calls. Their `produce_from_user` and `consume_to_user` adapters use Linux user-copy shims that report partial progress. They notify a host callback, which wakes the file adapter’s Linux wait queues; they do not bind a kernelet IRQ line.

*Proposed host creation and image reservation interfaces. `PipeCreateError` reports invalid capacity or exhausted allocation/accounting limits; `PipeError` distinguishes invalid arguments, an occupied role, unavailable data or space, closure, and reset. The exact error discriminants remain to be fixed with the service ABI. `Error` is vOSTD’s memory-access error. The creation signature shows the returned ownership; its final form must also carry checked accounting authority.*

```rust
// Host-only creation; the accounting-authority argument remains to be defined.
pub fn create_pipe(capacity: usize)
    -> Result<(Producer, Consumer, PipeControl), PipeCreateError>;

impl Producer {
    pub fn try_reserve(&mut self, limit: usize)
        -> Result<ProducerReservation<'_>, PipeError>;
}
impl Consumer {
    pub fn try_reserve(&mut self, limit: usize)
        -> Result<Option<ConsumerReservation<'_>>, PipeError>;
}
impl ProducerReservation<'_> {
    pub fn produce(&mut self, src: &mut VmReader)
        -> Result<usize, (Error, usize)>;
    pub fn commit(self, bytes: usize) -> Result<(), PipeError>;
}
impl ConsumerReservation<'_> {
    pub fn consume(&mut self, dst: &mut VmWriter)
        -> Result<usize, (Error, usize)>;
    pub fn commit(self, bytes: usize) -> Result<(), PipeError>;
}
```

`try_reserve` does not sleep or wait for data or space. A zero limit is invalid. A full producer or empty open consumer returns `WouldBlock`; an empty pipe whose producer has closed returns `Ok(None)` to its still-open consumer, meaning end-of-file (EOF). Repeated transfer calls advance within a reservation, and commit rejects a prefix longer than the recorded progress. User-memory access can fault and report partial progress even though reservation itself is nonblocking.

A reservation borrows its endpoint mutably. Host checks must also reject a second reservation or endpoint transfer while a reservation is active, because safe code can forget the first reservation. Forgetting it retains charged storage; it does not permit a second owner to reuse that range.

## Vectored I/O

Asterinas’s `MultiRead` and `MultiWrite` traits in `../kernel/core/src/util/iovec.rs` describe collections of application-memory ranges. Their transfer methods need a bounded VM writer or reader. The image-side callback forms provide that view without making the TypedIO core depend on kernel-local traits.

*Proposed image-side reservation extensions. `Infallible` describes access to the retained pipe storage; application-memory faults still report a transferred prefix.*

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

The callback cannot retain its VM view beyond the borrow. The image half checks the reported count against the offered range. Incorrect counts can corrupt the stream but cannot extend memory authority. Guest application copies use vOSTD’s tenant fault-handling path; Linux user-copy helpers are for host applications, whose address spaces have Linux’s normal mapping machinery.

The socket adapter returns immediately for zero-length I/O. Otherwise it reserves, transfers, and commits the successfully copied prefix. It must distinguish copying from publication: bytes copied into an unpublished producer reservation are not yet sent. A reset or close can reject publication after copying. Consumer copies can likewise modify application memory before a concurrent reset rejects commit; the syscall-visible partial-result rule for that race is [still required](open-questions.md#pipe-finalization-and-readiness).

Peeking copies from a consumer reservation and commits zero. A peek may stop at the contiguous boundary. Repeatedly reserving after `commit(0)` starts at the same unread byte and must not be used as a wraparound loop. Normal consuming I/O can cross the boundary with successive reservations.

## Closing a pipe

`PipeControl` stays with the backend when endpoints move into replies. It is host-local and cannot be transferred in a message. Close and reset change logical state without waiting for a copy already in progress.

*Proposed host-only control interface.*

```rust
impl PipeControl {
    pub fn close_producer(&self);
    pub fn close_consumer(&self);
    pub fn reset(&self);
}
```

| Transition | Effect |
|---|---|
| Close producer | Reject new production and later producer publication; published bytes drain to EOF |
| Close consumer | Reject new consumer reservations and producer publication; notify the producer |
| Reset | Reject both roles’ new reservations and commits; discard queued data logically |
| Drop reservation | Release its claim without publishing production or consuming data |

These transitions and commit are serialized under the host lock. Repeating close or reset does not reopen a role. A rejected finalization still releases its reservation; it must not leave a claim that the caller can accidentally retry. Storage remains retained until the transfer using that reservation has ended. Error precedence and consumer finalization after graceful consumer closure remain [open](open-questions.md#pipe-finalization-and-readiness).

Dropping a live `Producer` closes production; dropping a live `Consumer` closes consumption. Successful endpoint transfer relinquishes the sender’s role without closing it. Rejected transfer preserves the sender’s ownership. Dropping `PipeControl` releases that control handle without resetting other live handles. Final storage reclamation must occur in a context where freeing its host mapping is legal; the bounded cleanup handoff remains an implementation requirement.

Host reservation records identify the owning instance or host operation independently of guest objects. After all carriers of a dead instance have stopped, the framework can revoke that instance’s roles and cancel its abandoned reservations without invoking guest destructors. A reservation still used by a host copy or another instance continues to retain storage. Host metadata locks are acquired and released wholly inside host calls, so eviction cannot strand such a lock in guest execution.

## Notifications and readiness

**Readiness** is current state; an **event** is a latched reason to inspect that state. `SPACE_AVAILABLE` is a producer event for reusable capacity; `DATA_AVAILABLE` is a consumer event for published data. Each endpoint also records peer closure and reset as terminal events. `take_events` consumes causes, never the underlying EOF, closure, or reset state.

*Proposed side-effect-free snapshots. `free_bytes` and `available_bytes` are byte counts; `closed` reports peer-direction closure, and `reset` reports an aborted pipe.*

```rust
pub struct ProducerReadiness {
    pub free_bytes: usize,
    pub closed: bool,
    pub reset: bool,
}
pub struct ConsumerReadiness {
    pub available_bytes: usize,
    pub closed: bool,
    pub reset: bool,
}
impl Producer {
    pub fn readiness(&self) -> ProducerReadiness;
}
impl Consumer {
    pub fn readiness(&self) -> ConsumerReadiness;
}
```

The snapshot reads the host record under the pipe lock. It takes no reservation, changes no position, and latches no event. Counts describe storage, not permission to bypass an existing reservation. Socket `poll` uses this snapshot rather than reserve/cancel probes. EOF remains readable when the producer is closed and no bytes remain; a new poller can therefore observe EOF even after another caller consumed the close event.

<div class="background">

**I/O: readiness and polling.** `poll` and `epoll` let applications subscribe to readable or writable state without issuing a blocking transfer. These subscriptions exist independently of blocked readers and writers. Busy polling instead repeatedly checks state while consuming CPU time.

</div>

An **interest mask** selects ordinary readiness causes. The frontend combines blocked callers’ demand with poll subscriptions. Empty interest suppresses ordinary readiness notification, but terminal events remain eligible. Binding starts with delivery suppressed. `set_interest` replaces the mask and suppresses delivery; enabling a cause checks current readiness so an already-ready endpoint cannot be missed. Disabling it clears obsolete ordinary causes, not terminal state.

The frontend must schedule its serialized service worker after each interest change. That worker takes events, obtains a readiness snapshot, updates local polling state, wakes waiters, and performs the [rearm handshake](interrupts.md#draining-and-re-enabling-notifications). Rearming checks pending eligible causes under the publication lock, not the continuously ready level, so a full pipe cannot generate an endless interrupt loop merely because it remains readable. Host notifiers must provide the equivalent publish/check/wake guarantee for host wait queues, without guest dispatch.

Payload publication and capacity release can latch an interested cause. Reserving bytes alone sends no notification. Releasing a contended reservation, including a zero-byte commit, must wake a caller waiting for that role. The precise distinction between storage readiness and reservation contention remains [to be fixed](open-questions.md#pipe-finalization-and-readiness); treating every reserve/commit pair as a new readiness edge would create needless notifications.

A blocking frontend installs demand and registers its waiter before its final condition check. It releases the endpoint lock before sleeping and retries the full operation after waking. The snapshot is advisory: a competing caller may consume the available bytes first. Neither IRQ callbacks nor host notifier callbacks perform application-memory copies.

At the socket layer, readable payload or EOF supplies `IN`, reusable transmit capacity supplies `OUT`, receive-direction closure supplies `RDHUP`, and reset supplies `ERR`. Full closure supplies `HUP`. These names are socket poll flags, not pipe event bits; their exact combinations across half-close and reset must be tested with the socket state machine. Terminal state cannot disappear merely because a notification was consumed.
