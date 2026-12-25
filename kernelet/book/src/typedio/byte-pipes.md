# Byte pipes and reservations

A stream needs to preserve byte order across calls and reuse storage as the reader consumes data. A **byte pipe** is shared storage that carries ordered bytes in one direction, from its `Producer` endpoint to its `Consumer` endpoint; a connection uses two pipes. A safe backend requests their creation through the host framework, which reserves capacity and transfers the data endpoints in a connection event. The backend retains generic pipe-close authority, described below.

A pipe uses a circular buffer with host-owned, untyped, zero-initialized storage and trusted indexes. A **reservation** claims a contiguous range while bytes are transferred.

Each pipe has its own metadata lock and readiness state, avoiding the experiment’s global wake queue. Shared IRQ lines can still schedule several sources’ service routines. Registry lookup and accounting remain bounded operations whose contention must be measured separately.

`ProducerReservation::produce` transfers bytes into that range; `ConsumerReservation::consume` transfers bytes out. Both use `commit` to finalize recorded progress: the producer publishes a prefix, and the consumer releases a prefix for reuse. The direct transfer helpers report partial faults so correct callers can commit only the transferred bytes.

`try_reserve` never sleeps or waits for space or data. Its `limit` is an upper bound: any nonempty contiguous range can satisfy the call, even if it is shorter than requested. A zero limit is invalid. A full producer or empty open consumer returns `WouldBlock`; an empty closed consumer reports end-of-file. Wraparound is handled with successive reservations.

Each reservation holds `&mut` access to its endpoint until it is committed or dropped. Endpoints are move-only, so safe code cannot create a second reservation or move an endpoint while that borrow is live. The frontend serializes concurrent application calls; vOSTD and the host still enforce reservation ownership at runtime, including when safe code forgets a reservation.

*Proposed common byte-pipe APIs. Private fields also track the claimed range and transferred prefix. `produce` and `consume` may be called repeatedly within the reservation; each advances through its remaining range.*

```rust
impl Producer {
    /// Reserves up to `limit` bytes without waiting; returns `WouldBlock` if full.
    pub fn try_reserve(&mut self, limit: usize)
        -> Result<ProducerReservation<'_>, PipeError>;
}

pub struct ProducerReservation<'a> {
    producer: &'a mut Producer,
    // Private range and progress state.
}

impl ProducerReservation<'_> {
    /// Produces bytes directly from `src`, reporting partial progress on a fault.
    pub fn produce(&mut self, src: &mut VmReader)
        -> Result<usize, (Error, usize)>;

    /// Publishes a produced prefix and releases unused capacity.
    /// Rejects a length beyond the progress recorded by transfer operations.
    pub fn commit(self, bytes: usize) -> Result<(), PipeError>;
}

impl Consumer {
    /// Reserves available data without waiting; `Ok(None)` means end-of-file.
    /// Returns `WouldBlock` if empty but still open.
    pub fn try_reserve(&mut self, limit: usize)
        -> Result<Option<ConsumerReservation<'_>>, PipeError>;
}

pub struct ConsumerReservation<'a> {
    consumer: &'a mut Consumer,
    // Private range and progress state.
}

impl ConsumerReservation<'_> {
    /// Consumes bytes directly into `dst`, reporting partial progress on a fault.
    pub fn consume(&mut self, dst: &mut VmWriter)
        -> Result<usize, (Error, usize)>;

    /// Releases a consumed prefix; the remaining bytes stay available.
    /// Rejects a length beyond the progress recorded by transfer operations.
    pub fn commit(self, bytes: usize) -> Result<(), PipeError>;
}
```

*Proposed production through a connected, mutable `tx: Producer`. `reader` is an OSTD `VmReader`; `partial_result` separates the transferred count from an optional memory fault.*

```rust
let mut reservation = tx.try_reserve(reader.remain())?;
let (n, fault) = partial_result(reservation.produce(reader));
reservation.commit(n)?;
```

The caller reports `n` and any fault using its device API’s partial-I/O rules. After `commit` returns, the mutable borrow ends and `tx` can be used again. The consumer follows the same sequence with `try_reserve`, `consume`, and `commit`, handling `Ok(None)` as end-of-file. Nonblocking reservation does not imply that accessing application memory cannot fault; no pipe metadata lock is held during the payload transfer.

## Vectored I/O

Asterinas socket callers supply `MultiRead` and `MultiWrite`, which operate on collections of application-memory ranges. Their [existing methods](https://github.com/asterinas/asterinas/blob/ab9a4cfdc726263b3f41ccea0337633e24b443fc/kernel/core/src/util/iovec.rs) need a bounded OSTD writer or reader, rather than exposing one underlying buffer. The following reservation-scoped callbacks bridge those interfaces without a staging copy or a dependency from vOSTD on kernel-local traits.

*Proposed generic reservation extensions. `Infallible` describes the retained pipe-side memory; application-memory access can still report a fault.*

```rust
impl ProducerReservation<'_> {
    /// Lends bounded pipe storage to a local producer and records its progress.
    pub fn produce_with<F>(&mut self, transfer: F) -> Result<usize, (Error, usize)>
    where
        F: for<'a> FnOnce(&mut VmWriter<'a, Infallible>)
            -> Result<usize, (Error, usize)>;
}

impl ConsumerReservation<'_> {
    /// Lends bounded pipe data to a local consumer and records its progress.
    pub fn consume_with<F>(&mut self, transfer: F) -> Result<usize, (Error, usize)>
    where
        F: for<'a> FnOnce(&mut VmReader<'a, Infallible>)
            -> Result<usize, (Error, usize)>;
}
```

The callback cannot retain its VM view beyond the reservation’s borrow. The framework checks reported progress against the offered range, then records that count for `commit`; the direct `produce`/`consume` helpers measure their own transfer progress. A faulty callback can misreport progress and corrupt its stream, but cannot access beyond the reservation or expose uninitialized storage. Pipe storage is initialized before first exposure to a new pipe or protection scope; returned counts never grant memory authority.

*Proposed Asterinas adapter fragment. `source: &mut dyn MultiRead` is kernel-local; zero-length I/O returns before reservation. The adapter holds no socket-state spin lock during application-memory access.*

```rust
let mut reservation = tx.try_reserve(source.sum_lens())?;
let (n, fault) = partial_result(reservation.produce_with(|dst| source.read(dst)));
reservation.commit(n)?;
```

The receive adapter similarly uses `consume_with(|src| destination.write(src))`. It commits the reported prefix, or commits zero when peeking without consuming. A driver serializes use of each endpoint with a sleepable lock and releases it before waiting for pipe readiness.

## Closing a pipe

Closing a connection needs authority that remains with its backend after the data endpoints move. Generic host pipe creation therefore also returns a host-local `PipeControl`, retained by the creator and not exchangeable. It identifies only that pipe and can be obtained only through checked creation; the safe Vsock backend owns the mapping from a flow to its pipe controls.

*Proposed host-only control API; these methods return without waiting for active transfers.*

```rust
impl PipeControl {
    /// Stops new production and later publication; published bytes drain to EOF.
    pub fn close_producer(&self);
    /// Stops further reservations and production; notifies the producer of closure.
    pub fn close_consumer(&self);
    /// Stops both endpoints and discards queued data.
    pub fn reset(&self);
}
```

Close, reset, reserve, and commit are ordered under the pipe’s host lock. Closing production rejects new producer reservations and later producer commits; closing consumption also rejects new consumer reservations and producer publication. Reset rejects new producer and consumer reservations and their commits.

An already-running transfer may finish, but its reservation still retains storage and can be finalized for cleanup. Unpublished production is discarded, so a forgotten reservation cannot delay logical closure, although it can retain charged storage until access is known to have ended.

Dropping a reservation cancels uncommitted progress: a producer returns capacity, while a consumer leaves its data available. Both paths reevaluate readiness, including cancellation of a zero-byte prefix. Forgetting a reservation keeps it charged and prevents another reservation or endpoint transfer; explicit close/reset can still signal terminal state while retaining storage.

Dropping a live `Producer`, including one discarded with a completion, closes production and relinquishes its role; dropping a `Consumer` closes consumption and relinquishes its role. Successful transfer disarms the sender’s wrapper without closing the transferred role; rejection restores ownership.

Dropping `PipeControl` releases only that control handle and does not reset live endpoints. These handle drops are bounded and non-sleeping; deferred reclamation uses already reserved records and never releases storage beneath a reservation.

Forgotten handles remain charged. Instance death revokes its roles through host records after stopping carriers, without running `Drop`; active accesses still retain storage.

## Notifications and readiness

Notifications should announce possible progress to an interested driver. Reserving bytes publishes neither data nor returned capacity and sends no readiness notification. This follows the [Kernelet Vsock notification experiment](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/book/src/design-proposals/2026-11-06-kernelet-vsock.md#profiling-and-the-reviewed-optimization): avoiding needless wakeups matters even when payload already uses shared storage.

**Readiness** means that an operation can proceed without waiting. `SpaceAvailable` means the producer can reserve at least one byte; `DataAvailable` means the consumer can reserve published data. These predicates include reservation ownership, not just ring positions. Readiness is advisory: callers still handle `WouldBlock` and a prefix shorter than requested.

Every commit or cancellation checks both endpoints and latches an interested cause when readiness changes from false to true. This includes releasing an occupied role with a zero-byte commit or reservation drop, even though no byte counter changes. Closure and errors have separate terminal causes.

<div class="background">

**I/O: readiness notification and polling.** Linux `poll` and `epoll` let applications wait for readiness, such as readable data, without issuing a blocking read. Their subscriptions can therefore exist independently of blocked readers or writers. Busy polling instead repeatedly checks for work while consuming CPU time, rather than sleeping for notification.

</div>

A frontend supplies an **interest mask** selecting the readiness causes it needs. It combines local blocking demand with independent poll/epoll subscriptions; the absence of a blocked read or write never proves that nobody is polling. vOSTD sees only the aggregate mask and an IRQ binding, not socket policy or task-wakeup registrations. An empty mask suppresses ordinary readiness delivery, while terminal causes remain pending for a bound driver.

*Proposed endpoint notification APIs. `ProducerInterest` selects `SPACE_AVAILABLE`; `ConsumerInterest` selects `DATA_AVAILABLE`. Both support `empty()`. Event sets contain those readiness causes plus closure and errors.*

```rust
impl Producer {
    /// Binds a line with empty readiness interest and delivery suppressed.
    pub fn bind_irq(&mut self, line: &IrqLine) -> Result<(), BindError>;
    /// Replaces readiness interest and suppresses delivery until service/rearm.
    pub fn set_interest(&mut self, interest: ProducerInterest)
        -> Result<(), PipeError>;
    /// Takes pending causes without reserving bytes or changing interest.
    pub fn take_events(&mut self) -> ProducerEvents;
    /// Enables delivery only if no eligible cause remains; otherwise returns false.
    pub fn rearm_irq(&mut self) -> bool;
}

impl Consumer {
    /// Binds a line with empty readiness interest and delivery suppressed.
    pub fn bind_irq(&mut self, line: &IrqLine) -> Result<(), BindError>;
    /// Replaces readiness interest and suppresses delivery until service/rearm.
    pub fn set_interest(&mut self, interest: ConsumerInterest)
        -> Result<(), PipeError>;
    /// Takes pending causes without reserving bytes or changing interest.
    pub fn take_events(&mut self) -> ConsumerEvents;
    /// Enables delivery only if no eligible cause remains; otherwise returns false.
    pub fn rearm_irq(&mut self) -> bool;
}
```

Interest updates, reservation state changes, and rearming share the pipe's host lock. Enabling a previously disabled cause checks current readiness and latches it if already true; binding or updating interest also observes terminal state. Disabling a cause removes its obsolete readiness bit but preserves closure and errors. `rearm_irq` checks pending eligible causes, rather than repeatedly testing an already-ready level, so a continuously ready endpoint cannot cause an interrupt loop.

*Proposed initial Asterinas receive setup. Keep read interest enabled for sockets exposed to polling until subscriber lifetimes can be tracked reliably. The preallocated worker services pending causes and rearms; the producer uses `SPACE_AVAILABLE` in the same way.*

```rust
rx.set_interest(ConsumerInterest::DATA_AVAILABLE)?;
service.schedule();
```

A frontend with reliable subscription tracking updates the aggregate mask only when demand changes. It may select `empty()` only when neither blocking callers nor poll subscribers need ordinary readiness; every update schedules service before rearming.

A blocking frontend installs demand before its final readiness check. Its local wait primitive registers before retrying the entire reserve–transfer–commit operation, then sleeps only if progress remains impossible. The [Asterinas adapter](vsock.md#data-path-and-waiting-policy) preserves signal-aware waits and balances each caller’s demand without removing other waiters or poll subscriptions.

Publication before interest installation is found by the installation check or retry; publication afterward leaves a pending cause. The worker updates local readiness and wakes waiters before rearming.

The endpoint lock serializes interest updates with local I/O and is released before sleeping. IRQ callbacks only schedule work; pending causes survive suppression and a reservation’s mutable borrow.

The [shared IRQ rules](interrupts.md) still govern delivery and teardown. Terminal notification is never conditional on ordinary readiness interest. A close racing registration or rearming must either be observed synchronously or leave a pending terminal cause; it cannot require another data commit. Instance death must publish its terminal state without waiting for a lock held by an evicted carrier, with retained host records supporting any deferred cleanup.
