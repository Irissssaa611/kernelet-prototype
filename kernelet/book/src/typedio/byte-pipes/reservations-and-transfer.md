# Reservations and Transfer

A byte pipe transfers data in two stages: **reserve** a contiguous range,
then **transfer** bytes into or out of that range.
The reservation holds a mutable borrow on its endpoint, so no other code
can reserve or transfer through that endpoint until the reservation is
committed or dropped.

## Endpoints

`Producer` and `Consumer` are move-only types — neither `Copy` nor `Clone`.
A frontend that holds a `Producer` has the exclusive right to write into
that direction of the pipe.
A frontend that holds a `Consumer` has the exclusive right to read from
that direction.

Endpoints can be transferred between a kernelet and the host as part of a
connection handshake (a vsock `Established` event delivers both endpoints
to the connecting frontend), but transfer is rejected while a reservation
is outstanding.

## Reservation

`try_reserve` claims a contiguous range of the pipe buffer:

```rust
impl Producer {
    pub fn try_reserve(&mut self, limit: usize)
        -> Result<ProducerReservation<'_>, PipeError>;
}

impl Consumer {
    pub fn try_reserve(&mut self, limit: usize)
        -> Result<Option<ConsumerReservation<'_>>, PipeError>;
}
```

- `limit` is an upper bound. The returned reservation may cover fewer bytes
  than requested — any nonempty contiguous range satisfies the call.
- A zero limit is invalid.
- `Producer::try_reserve` returns `WouldBlock` when the pipe is full.
- `Consumer::try_reserve` returns `WouldBlock` when the pipe is empty but
  the producer side is still open, or `Ok(None)` when the pipe is empty
  and the producer has closed (end-of-file).
- `try_reserve` never sleeps and never waits for space or data.

The reservation holds `&mut` access to its endpoint.
Safe Rust's borrow rules prevent a second reservation or endpoint transfer
while the reservation is live.
vOSTD and the host framework still enforce this at runtime as a defense
against forgotten reservations.

## Transfer

Each reservation provides a method to move bytes:

```rust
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

`produce` copies bytes from a `VmReader` (the application's memory) into the
reserved pipe range.
`consume` copies bytes from the reserved pipe range into a `VmWriter`
(the application's destination).

Both report partial progress on a fault: the returned `usize` is the number
of bytes successfully transferred, and the error reports where the fault
occurred.
The caller commits only the transferred prefix.

## Commit

`commit` publishes the transferred bytes and releases the unused remainder
of the reserved range.
For the producer, publication makes the bytes visible to the consumer.
For the consumer, the released range becomes available for the producer
to overwrite.

After `commit` returns, the mutable borrow on the endpoint ends and the
endpoint can be used again for another reservation.

`commit` rejects a byte count beyond the progress recorded by transfer
operations — a call to `commit(4096)` after `produce` returned 1024 is
rejected.

**Dropping a reservation** (without calling `commit`) cancels uncommitted
progress:
- A dropped `ProducerReservation` returns the reserved capacity without
  publishing any bytes.
- A dropped `ConsumerReservation` leaves the reserved data in the pipe,
  still available for the next consumer to read.

Both paths reevaluate readiness after the drop —
capacity or data may have become available as a result.

## Example: producing bytes

```rust
// tx: Producer, reader: VmReader
let mut reservation = tx.try_reserve(reader.remain())?;
let (n, fault) = match reservation.produce(reader) {
    Ok(n) => (n, None),
    Err((e, n)) => (n, Some(e)),
};
reservation.commit(n)?;
// tx is usable again after commit
```

## Example: consuming bytes

```rust
// rx: Consumer, writer: VmWriter
match rx.try_reserve(limit)? {
    Some(mut reservation) => {
        let (n, fault) = match reservation.consume(writer) {
            Ok(n) => (n, None),
            Err((e, n)) => (n, Some(e)),
        };
        reservation.commit(n)?;
    }
    None => {
        // End-of-file: producer closed and no data remains.
    }
}
```

## Vectored I/O

Asterinas socket callers use `MultiRead` and `MultiWrite` — collections of
application-memory ranges — rather than single `VmReader`/`VmWriter` values.
Converting these into a single contiguous buffer would add a staging copy.

Instead, each reservation type provides a callback-based extension that
lends the pipe's storage to a local transfer function:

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

The callback receives a `VmWriter` (for production) or `VmReader` (for
consumption) scoped to the reservation's range.
Pipe storage is `Infallible` — accessing it never faults.
The application memory the callback reads or writes may fault;
the callback reports partial progress the same way `produce` and `consume` do.

The callback cannot retain its VM view beyond the reservation's borrow.
The framework checks reported progress against the offered range and records
that count for `commit`.

Asterinas adapters use these callbacks to bridge the existing `MultiRead`/
`MultiWrite` interface without a dependency from vOSTD on kernel-local traits:

```rust
// source: &mut dyn MultiRead (kernel-local)
let mut reservation = tx.try_reserve(source.sum_lens())?;
let (n, fault) = match reservation.produce_with(|dst| source.read(dst)) {
    Ok(n) => (n, None),
    Err((e, n)) => (n, Some(e)),
};
reservation.commit(n)?;
```

## Wraparound

The pipe buffer is circular.
When the available range wraps around the end of the buffer, `try_reserve`
returns the first contiguous segment.
The caller transfers, commits, and calls `try_reserve` again to get the
second segment.

No single reservation spans the wraparound point.
The frontend's I/O loop handles this naturally: reserve, transfer, commit,
repeat until the application's bytes are exhausted or the pipe is full.

## What does not belong here

- How pipes are closed, how readiness notifications work, and how endpoints
  behave when dropped or transferred:
  [Lifecycle and notifications](lifecycle-and-notifications.md).
- How the vsock backend creates pipes and delivers endpoints during
  connection setup: [Device designs](../devices/README.md).
- Exact signatures, error variants, and the `PipeError` type definition:
  [Interface specifications](../interface-spec/README.md).