# Byte Pipes

```rust
//! Transfer ordered bytes through a Producer and Consumer. Reserve space
//! or data, copy within the claim and commit progress. Drop an unfinished
//! claim to roll it back. Each endpoint serializes its own operations.
```

**Implementation scope** · Repository paths at `dcf1ae3c6`

| Work | Interface and source |
|---|---|
| Reuse | Use `VmReader` and `VmWriter` from `kernelet/vostd/src/mm/io.rs`. Socket adapters can call `MultiRead::read` and `MultiWrite::write` from `kernel/core/src/util/iovec.rs` inside scoped callbacks. |
| Adapt | Bind endpoint events to the same [virtual IRQ port](device-and-queue.md#interrupt-delivery) as queues. Keep the socket adapters in the kernel because the vectored I/O traits are crate-private. |
| New | Implement all declarations below. The local `Producer` and `Consumer` in `kernel/libs/ring-buffer/src/lib.rs` share a local ring. TypedIO needs transferable roles, host-checked reservations and revocation. Exact claims and thresholds support the later record mode. |

The host creates and resets pipes through [host pipe control](../framework/backend-api.md#host-pipe-control).

## Writing

Both endpoints are Send and move-only. Serialize access per direction.
For either `bind_irq`, allocation or quota failure returns `BindError::NoResources`
with the endpoint unbound. Binding samples existing terminal state.
Closure and reset remain observable after events are taken.
Keep terminal bits independent of ordinary interest. Reset supersedes closure for I/O.
On reset reject further reservations and commits with `PipeError::Reset`.
For a valid stream request return the largest contiguous prefix up to the limit,
the ring boundary and the available count.

```rust
/// The writing endpoint of a byte pipe.
/// Move-only — neither `Copy` nor `Clone`.
///
/// Holding a `Producer` grants the exclusive right to write into that
/// direction of the pipe.  Dropping a live `Producer` closes production
/// and relinquishes the producer role.
pub struct Producer { /* private */ }

impl Producer {
    /// Reserves a contiguous range of the pipe buffer for writing.
    ///
    /// Zero returns InvalidArg. Reset revokes the claim. Closure of either
    /// endpoint returns Closed. A forgotten claim returns WouldBlock
    /// until revocation. Commit or drop before borrowing again.
    ///
    /// # Input
    /// - `limit: usize` — an upper bound in bytes.  Must be nonzero.
    ///   The returned reservation may cover fewer bytes than `limit`.
    ///
    /// # Output
    /// - `Ok(reservation)`: a `ProducerReservation` holding `&mut self`.
    /// - `Err(PipeError::WouldBlock)`: the pipe is full.
    ///
    /// # Context
    /// Non-sleeping.  Never waits for space.
    pub fn try_reserve(
        &mut self,
        limit: usize,
    ) -> Result<ProducerReservation<'_>, PipeError>;

    /// Binds a local IRQ line with empty readiness interest and
    /// delivery suppressed.
    ///
    /// Keep line alive. InvalidLine indicates a stale generation and
    /// AlreadyBound indicates an existing binding. Set interest, drain events
    /// and rearm after success.
    ///
    /// # Context
    /// Sleepable.  May allocate.
    pub fn bind_irq(&mut self, line: &IrqLine) -> Result<(), BindError>;

    /// Disable routing and synchronize with dispatch before releasing
    /// the line. Sleepable outside callbacks. NotBound means no route.
    /// Drop invalidates a remaining route and defers synchronization.
    pub fn unbind_irq(&mut self) -> Result<(), BindError>;

    /// Replaces the readiness interest mask and suppresses delivery
    /// until the next `rearm_irq`.
    ///
    /// Latch any newly enabled condition already true under the pipe lock.
    /// Disabling ordinary interest preserves terminal events. A reset returns
    /// Reset.
    ///
    /// # Input
    /// - `interest: ProducerInterest` — the readiness causes the
    ///   frontend currently needs.  `ProducerInterest::empty()` means
    ///   no ordinary readiness causes (terminal causes still deliver).
    ///
    /// # Context
    /// Non-sleeping.  Shares the pipe's host lock.
    pub fn set_interest(
        &mut self,
        interest: ProducerInterest,
    ) -> Result<(), PipeError>;

    /// Non-sleeping snapshot under the pipe lock. Report current space
    /// at the poll threshold, head demand if installed, and terminal state,
    /// independent of interest. Never clear events or change a claim.
    pub fn readiness(&self) -> ProducerEvents;

    /// Atomically takes and clears pending readiness and terminal
    /// causes.
    ///
    /// # Context
    /// Non-sleeping.
    pub fn take_events(&mut self) -> ProducerEvents;

    /// Enables delivery only if no eligible cause remains pending.
    ///
    /// # Output
    /// - `true`: delivery was enabled with no eligible cause pending
    ///   under the pipe lock.
    /// - `false`: retry after draining if bound. Unbound returns false.
    ///
    /// # Context
    /// Non-sleeping.  The check and enabling share the pipe's host lock.
    pub fn rearm_irq(&mut self) -> bool;
}
```

## Reading

```rust
/// The reading endpoint of a byte pipe.
/// Move-only — neither `Copy` nor `Clone`.
///
/// Holding a `Consumer` grants the exclusive right to read from that
/// direction of the pipe.  Dropping a live `Consumer` closes consumption
/// and relinquishes the consumer role.
pub struct Consumer { /* private */ }

impl Consumer {
    /// Reserves available data for reading.
    ///
    /// Zero returns InvalidArg. Reset revokes the claim. A closed local
    /// endpoint returns Closed. A forgotten claim returns WouldBlock
    /// until revocation. Commit or drop before borrowing again.
    ///
    /// # Input
    /// - `limit: usize` — an upper bound in bytes.  Must be nonzero.
    ///
    /// # Output
    /// - `Ok(Some(reservation))`: a `ConsumerReservation` holding
    ///   `&mut self`.  Data is available.
    /// - `Ok(None)`: end-of-file — the producer has closed and no
    ///   data remains.
    /// - `Err(PipeError::WouldBlock)`: the pipe is empty but the
    ///   producer is still open.
    ///
    /// # Context
    /// Non-sleeping.  Never waits for data.
    pub fn try_reserve(
        &mut self,
        limit: usize,
    ) -> Result<Option<ConsumerReservation<'_>>, PipeError>;

    /// Bind a live callback line in sleepable context with delivery suppressed.
    /// Returns InvalidLine for a stale line or AlreadyBound for a second binding.
    pub fn bind_irq(&mut self, line: &IrqLine) -> Result<(), BindError>;

    /// Disable routing and synchronize with dispatch before releasing
    /// the line. Sleepable outside callbacks. NotBound means no route.
    /// Drop invalidates a remaining route and defers synchronization.
    pub fn unbind_irq(&mut self) -> Result<(), BindError>;

    /// Replace data interest without sleeping and suppress delivery until rearm.
    /// Latch already readable data on enable. Preserve terminal causes on disable.
    /// Returns Reset if the endpoint has been revoked.
    pub fn set_interest(&mut self, interest: ConsumerInterest) -> Result<(), PipeError>;

    /// Non-sleeping snapshot under the pipe lock, independent of interest.
    /// Report DATA_AVAILABLE together with PRODUCER_CLOSED while draining.
    /// Neither clear events nor reserve bytes. RESET precludes readable data.
    pub fn readiness(&self) -> ConsumerEvents;

    /// Take and clear pending causes without sleeping or consuming bytes.
    pub fn take_events(&mut self) -> ConsumerEvents;

    /// Enable delivery without sleeping. On false drain again if bound.
    /// Unbound returns false.
    pub fn rearm_irq(&mut self) -> bool;
}
```

## Reservations and transfer

Use `vostd::Error` for copy failures and `PipeError` for reserve and commit.
Measure callback progress by checked subtraction of the initial VM cursor
from the final cursor, bounded by the offered span.
Reducing `limit()` changes remaining length without moving the cursor.
An out-of-span cursor fails with `(Error::InvalidArgs, 0)` and adds no progress.
A valid advance by `skip` counts as progress, so a producer callback must
initialize every byte it reports. Keep the storage initialized even on misuse.
For each copy acquire a live access guard before exposing a VM view.
If revocation already won, return `(Error::AccessDenied, 0)` without calling
the callback. Release the guard on return. A later failed commit publishes
nothing and cannot undo bytes already written to application memory.

```rust
/// A write claim spanning one contiguous range or two for an exact claim.  Holds `&'a mut Producer`.
///
/// Dropping without `commit` returns the reserved capacity without
/// publishing any bytes.
pub struct ProducerReservation<'a> {
    // Private: &'a mut Producer, range, progress.
}

impl ProducerReservation<'_> {
    /// Remaining logical bytes across all spans. Non-sleeping.
    pub fn remaining(&self) -> usize;

    /// Copies bytes from `src` into the reserved pipe range.
    ///
    /// Run faultable copies in task context. Each call advances within the
    /// same claim. Return the byte count or the error and completed prefix.
    ///
    /// # Output
    /// - `Ok(n)`: `n` bytes transferred.
    /// - `Err((error, n))`: fault after `n` bytes transferred.
    ///   A stream may commit the recorded prefix. Drop a failed exact claim.
    pub fn produce(
        &mut self,
        src: &mut VmReader,
    ) -> Result<usize, (Error, usize)>;

    /// Lends bounded pipe storage to a local transfer function.
    ///
    /// Offer one contiguous span per call. Repeat across wrap while
    /// remaining() is positive. Stop on zero progress or a fault.
    /// Count the measured cursor advance even on fault. A mismatched
    /// reported count returns (Error::InvalidArgs, measured).
    /// The callback receives a `VmWriter` scoped to the reservation.
    /// Pipe storage is `Infallible` — accessing it never faults.
    /// Application memory the callback reads may fault.
    ///
    /// Run faultable copies in task context. Each call advances within the
    /// same claim. Return the byte count or the error and completed prefix.
    ///
    /// # Output
    /// - `Ok(n)`: `n` bytes transferred (as reported by the callback).
    /// - `Err((error, n))`: fault after `n` bytes.
    pub fn produce_with<F>(
        &mut self,
        transfer: F,
    ) -> Result<usize, (Error, usize)>
    where
        F: for<'a> FnOnce(&mut VmWriter<'a, Infallible>)
            -> Result<usize, (Error, usize)>;

    /// Publishes `bytes` of produced data and releases unused capacity.
    ///
    /// # Input
    /// - `bytes: usize` — must not exceed the progress recorded by
    ///   `produce` or `produce_with`.  Rejected otherwise.
    ///
    /// Consumes `self`.  After `commit`, the `Producer` can be used
    /// again.
    ///
    /// Non-sleeping. Return TooManyBytes for excess progress. An exact claim
    /// requires full progress and full commit or returns InvalidArg. Reset
    /// and Closed report revocation. Failure rolls back the claim.
    pub fn commit(self, bytes: usize) -> Result<(), PipeError>;
}

/// A reserved range of available data.  Holds `&'a mut Consumer`.
///
/// Dropping without `commit` leaves the reserved data available for
/// the next consumer to read.
pub struct ConsumerReservation<'a> {
    // Private: &'a mut Consumer, range, progress.
}

impl ConsumerReservation<'_> {
    /// Remaining logical bytes across all spans. Non-sleeping.
    pub fn remaining(&self) -> usize;

    /// Copies bytes from the reserved pipe range into `dst`.
    ///
    /// Run faultable copies in task context. Each call advances within the
    /// same claim. Return the byte count or the error and completed prefix.
    ///
    /// # Output
    /// - `Ok(n)`: `n` bytes transferred.
    /// - `Err((error, n))`: fault after `n` bytes.
    pub fn consume(
        &mut self,
        dst: &mut VmWriter,
    ) -> Result<usize, (Error, usize)>;

    /// Lends bounded pipe data to a local transfer function.
    ///
    /// Offer one contiguous span per call. Repeat across wrap while
    /// remaining() is positive. Stop on zero progress or a fault.
    /// Count the measured cursor advance even on fault. A mismatched
    /// reported count returns (Error::InvalidArgs, measured).
    /// The callback receives a `VmReader` scoped to the reservation.
    /// Pipe data is `Infallible` — accessing it never faults.
    ///
    /// Run faultable copies in task context. Each call advances within the
    /// same claim. Return the byte count or the error and completed prefix.
    pub fn consume_with<F>(
        &mut self,
        transfer: F,
    ) -> Result<usize, (Error, usize)>
    where
        F: for<'a> FnOnce(&mut VmReader<'a, Infallible>)
            -> Result<usize, (Error, usize)>;

    /// Releases `bytes` of consumed data and keeps remaining bytes
    /// available.
    ///
    /// Consumes `self`.  After `commit`, the `Consumer` can be used
    /// again.
    ///
    /// Non-sleeping. Return TooManyBytes for excess progress. An exact claim
    /// requires full progress and full commit or returns InvalidArg. Reset
    /// and Closed report revocation. Failure rolls back the claim.
    pub fn commit(self, bytes: usize) -> Result<(), PipeError>;
}
```

## Interest and event types

```rust
bitflags::bitflags! {
    /// Ordinary write readiness requested by the frontend.
    pub struct ProducerInterest: u8 {
        /// The poll space threshold is satisfied.
        const SPACE_AVAILABLE = 1 << 0;
    }
}

bitflags::bitflags! {
    /// Ordinary read readiness requested by the frontend.
    pub struct ConsumerInterest: u8 {
        /// The reader can claim published bytes.
        const DATA_AVAILABLE = 1 << 0;
    }
}

bitflags::bitflags! {
    /// Write readiness and terminal events returned by take_events.
    pub struct ProducerEvents: u8 {
        /// The poll space threshold is satisfied.
        const SPACE_AVAILABLE = 1 << 0;
        /// Stop writes and wake waiting producers.
        const CONSUMER_CLOSED = 1 << 1;
        /// The pipe was reset. Discard unread bytes and wake waiters.
        const RESET = 1 << 2;
        /// The head writer can retry its exact reservation.
        const DEMAND_MET = 1 << 3;
    }
}

bitflags::bitflags! {
    /// Read readiness and terminal events returned by take_events.
    pub struct ConsumerEvents: u8 {
        /// The reader can claim published bytes.
        const DATA_AVAILABLE = 1 << 0;
        /// Drain remaining bytes before EOF.
        const PRODUCER_CLOSED = 1 << 1;
        /// The pipe was reset. Discard unread bytes and wake waiters.
        const RESET = 1 << 2;
    }
}
```

## Pipe errors

```rust
/// Failure to reserve, transfer or commit bytes.
pub enum PipeError {
    /// Insufficient space or data for this operation, or a busy role.
    WouldBlock,

    /// The requested range or byte count is invalid.
    InvalidArg,

    /// The `bytes` argument to `commit` exceeds recorded progress.
    TooManyBytes,
    /// Reset revoked the reservation or endpoint.
    Reset,
    /// The local role or the peer has closed and transfer cannot proceed.
    Closed,
}
```

## Exact reservations

The proposed extensions support records across wraparound. All methods are nonblocking.
The same endpoint borrow excludes a second reservation. Each reservation holds
its original start, total length, progress and generation. The host computes
the first span as `min(length, capacity - start)` and the second as the remainder.
Both spans use the existing bounded copy methods in logical order. Direct copies stop at the current span boundary. Loop for the second span before committing. A forgotten claim blocks both ordinary and exact reservations on its endpoint.

```rust
impl Producer {
    /// Claim exactly n free bytes, spanning the ring boundary if needed.
    /// Non-sleeping. InvalidArg covers zero and oversize. WouldBlock means
    /// insufficient total space or a busy producer. Closed and Reset
    /// end the operation.
    pub fn try_reserve_exact(&mut self, n: usize)
        -> Result<ProducerReservation<'_>, PipeError>;

    /// Replace the poll threshold and optional head writer demand atomically.
    /// Both active thresholds must be in 1..=capacity. Defaults are 1 and None.
    ///
    /// Non-sleeping. InvalidArg leaves thresholds unchanged. Latch
    /// SPACE_AVAILABLE for enabled poll interest and DEMAND_MET independently
    /// for head on rising edges or newly satisfied registrations. None
    /// withdraws head demand. Clear stale bits for changed thresholds
    /// before reevaluating. Reinstalling unchanged thresholds preserves
    /// cleared events. Return Reset on reset and Closed on consumer close.
    pub fn set_space_thresholds(&mut self, poll: usize, head: Option<usize>)
        -> Result<(), PipeError>;
}

impl Consumer {
    /// Copy the next four bytes without advancing and return the committed count
    /// from the same snapshot. Empty returns WouldBlock or Closed at EOF.
    /// A nonempty prefix shorter than four returns InvalidArg.
    ///
    /// Non-sleeping. Serialize with readers through the following exact claim.
    /// Read across wrap without reserving. A busy consumer returns
    /// WouldBlock. Reset returns Reset and invalidates the snapshot.
    pub fn peek_header(&mut self) -> Result<([u8; 4], usize), PipeError>;

    /// Claim exactly n published bytes under the same bounds as the writer.
    /// Non-sleeping. InvalidArg covers zero and oversize. WouldBlock means
    /// insufficient data with an open producer or a busy consumer.
    /// After producer close, drain complete claims and return Closed
    /// when fewer than n bytes remain. Reset revokes all claims.
    pub fn try_reserve_exact(&mut self, n: usize)
        -> Result<ConsumerReservation<'_>, PipeError>;
}

impl ConsumerReservation<'_> {
    /// Advance over unread bytes within the claim. Excess returns TooManyBytes
    /// without advancing. Skipped bytes count toward commit progress.
    ///
    /// Non-sleeping. Use for a truncated record before committing the full
    /// length.
    pub fn skip(&mut self, bytes: usize) -> Result<(), PipeError>;
}
```
