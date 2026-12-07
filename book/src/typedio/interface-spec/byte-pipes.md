# Byte Pipes

## `Producer`

```rust
/// The writing endpoint of a byte pipe.
/// Move-only — neither `Copy` nor `Clone`.
///
/// Holding a `Producer` grants the exclusive right to write into that
/// direction of the pipe.  Dropping a live `Producer` closes production
/// and relinquishes the producer role.
pub struct Producer { /* private */ }
```

---

## `Producer::try_reserve`

```rust
impl Producer {
    /// Reserves a contiguous range of the pipe buffer for writing.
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
}
```

**Essential.** `limit` is an upper bound, not an exact request.
Any nonempty contiguous range satisfies the call.
A full pipe returns `WouldBlock` immediately — the caller must retry
after `SPACE_AVAILABLE` is signaled.

**Relationships.**
- The returned `ProducerReservation` holds `&mut self` until committed
  or dropped.
- After `commit`, the reserved range is published and visible to the
  `Consumer` on the other end.

---

## `Producer::bind_irq`

```rust
impl Producer {
    /// Binds a local IRQ line with empty readiness interest and
    /// delivery suppressed.
    ///
    /// # Context
    /// Sleepable.  May allocate.
    pub fn bind_irq(&mut self, line: &IrqLine) -> Result<(), BindError>;
}
```

**Relationships.**
- After binding, call `set_interest` to select readiness causes,
  then handle pending events and call `rearm_irq`.

---

## `Producer::set_interest`

```rust
impl Producer {
    /// Replaces the readiness interest mask and suppresses delivery
    /// until the next `rearm_irq`.
    ///
    /// # Input
    /// - `interest: ProducerInterest` — the readiness causes the
    ///   frontend currently needs.  `ProducerInterest::empty()` means
    ///   no ordinary readiness causes (terminal causes still deliver).
    ///
    /// # Output
    /// - `Ok(())` or `Err(PipeError)`.
    ///
    /// # Context
    /// Non-sleeping.  Shares the pipe's host lock.
    pub fn set_interest(
        &mut self,
        interest: ProducerInterest,
    ) -> Result<(), PipeError>;
}
```

**Essential.** Updating interest checks current readiness under the
pipe lock.  If the newly enabled cause is already true, it is latched
immediately.
Disabling a cause removes its readiness bit but preserves closure
and error causes.

**Relationships.**
- Call before `rearm_irq` to ensure the latest interest is checked.

---

## `Producer::take_events`

```rust
impl Producer {
    /// Atomically takes and clears pending readiness and terminal
    /// causes.
    ///
    /// # Context
    /// Non-sleeping.
    pub fn take_events(&mut self) -> ProducerEvents;
}
```

**Relationships.**
- Used in the pipe service loop before reserving, transferring, and
  rearming.

---

## `Producer::rearm_irq`

```rust
impl Producer {
    /// Enables delivery only if no eligible cause remains pending.
    ///
    /// # Output
    /// - `true`: delivery was enabled with no eligible cause pending
    ///   under the pipe lock.
    /// - `false`: work remains.  Run another service pass.
    ///
    /// # Context
    /// Non-sleeping.  The check and enabling share the pipe's host lock.
    pub fn rearm_irq(&mut self) -> bool;
}
```

**Relationships.**
- The rearm handshake works identically to `Queue::rearm_irq`.
  See [Queue API](queue-api.md).

---

## `Consumer`

```rust
/// The reading endpoint of a byte pipe.
/// Move-only — neither `Copy` nor `Clone`.
///
/// Holding a `Consumer` grants the exclusive right to read from that
/// direction of the pipe.  Dropping a live `Consumer` closes consumption
/// and relinquishes the consumer role.
pub struct Consumer { /* private */ }
```

---

## `Consumer::try_reserve`

```rust
impl Consumer {
    /// Reserves available data for reading.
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
}
```

**Relationships.**
- `Ok(None)` means the producer called `close_producer` (or was dropped)
  and all published bytes have been consumed.

---

## `Consumer::bind_irq`, `set_interest`, `take_events`, `rearm_irq`

Same signatures and behavior as `Producer`, using `ConsumerInterest`
(`DATA_AVAILABLE`) and `ConsumerEvents` instead.

---

## `ProducerReservation<'a>`

```rust
/// A reserved contiguous range for writing.  Holds `&'a mut Producer`.
///
/// Dropping without `commit` returns the reserved capacity without
/// publishing any bytes.
pub struct ProducerReservation<'a> {
    // Private: &'a mut Producer, range, progress.
}

impl ProducerReservation<'_> {
    /// Copies bytes from `src` into the reserved pipe range.
    ///
    /// # Output
    /// - `Ok(n)`: `n` bytes transferred.
    /// - `Err((error, n))`: fault after `n` bytes transferred.
    ///   The caller commits only `n`.
    pub fn produce(
        &mut self,
        src: &mut VmReader,
    ) -> Result<usize, (Error, usize)>;

    /// Lends bounded pipe storage to a local transfer function.
    ///
    /// The callback receives a `VmWriter` scoped to the reservation.
    /// Pipe storage is `Infallible` — accessing it never faults.
    /// Application memory the callback reads may fault.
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
    /// # Output
    /// - `Ok(())`: bytes published, borrow released.
    /// - `Err(PipeError)`: `bytes` exceeds recorded progress.
    ///
    /// Consumes `self`.  After `commit`, the `Producer` can be used
    /// again.
    pub fn commit(self, bytes: usize) -> Result<(), PipeError>;
}
```

**Essential.** `produce` may be called multiple times within one
reservation.  `commit` publishes the cumulative transferred prefix.

---

## `ConsumerReservation<'a>`

```rust
/// A reserved range of available data.  Holds `&'a mut Consumer`.
///
/// Dropping without `commit` leaves the reserved data available for
/// the next consumer to read.
pub struct ConsumerReservation<'a> {
    // Private: &'a mut Consumer, range, progress.
}

impl ConsumerReservation<'_> {
    /// Copies bytes from the reserved pipe range into `dst`.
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
    /// The callback receives a `VmReader` scoped to the reservation.
    /// Pipe data is `Infallible` — accessing it never faults.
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
    pub fn commit(self, bytes: usize) -> Result<(), PipeError>;
}
```

---

## Interest and event types

```rust
bitflags::bitflags! {
    pub struct ProducerInterest: u8 {
        const SPACE_AVAILABLE = 1 << 0;
    }
}

bitflags::bitflags! {
    pub struct ConsumerInterest: u8 {
        const DATA_AVAILABLE = 1 << 0;
    }
}

bitflags::bitflags! {
    pub struct ProducerEvents: u8 {
        const SPACE_AVAILABLE = 1 << 0;
        const CONSUMER_CLOSED = 1 << 1;
    }
}

bitflags::bitflags! {
    pub struct ConsumerEvents: u8 {
        const DATA_AVAILABLE = 1 << 0;
        const PRODUCER_CLOSED = 1 << 1;
    }
}
```

**Relationships.**
- `set_interest` selects which causes the frontend currently needs.
- `take_events` returns the causes that have occurred.
- `CONSUMER_CLOSED` means the peer dropped its `Consumer` — further
  writes will not be read.
- `PRODUCER_CLOSED` means the peer dropped its `Producer` or the
  backend called `close_producer` — after draining remaining data,
  the consumer will see end-of-file.

---

## `PipeControl`

```rust
/// Host-local authority to close or reset a pipe.
/// Created alongside the data endpoints during pipe creation.
/// Not exchangeable — stays in the host.
pub struct PipeControl { /* private */ }

impl PipeControl {
    /// Rejects new producer reservations and later commits.
    /// Already-published bytes drain normally; the consumer sees
    /// end-of-file after they are exhausted.
    ///
    /// Returns without waiting for active transfers.
    pub fn close_producer(&self);

    /// Rejects new consumer reservations.
    /// The producer can still write, but no one will read.
    ///
    /// Returns without waiting for active transfers.
    pub fn close_consumer(&self);

    /// Rejects new reservations on both sides and discards all
    /// queued data.
    ///
    /// Returns without waiting for active transfers.
    pub fn reset(&self);
}
```

**Relationships.**
- Owned by the safe backend that created the pipe.
- Dropping `PipeControl` releases only the control handle; the pipe
  storage is retained until both endpoints are dropped or the owning
  instance dies.

---

## `PipeError`

```rust
pub enum PipeError {
    /// The pipe is full (producer) or empty-with-producer-open (consumer).
    WouldBlock,

    /// The requested range or byte count is invalid.
    InvalidArg,

    /// The `bytes` argument to `commit` exceeds recorded progress.
    TooManyBytes,
}
```