# DMA Buffers

TypedIO reuses OSTD's existing DMA buffer types.
This specification covers the types and methods that are relevant to
TypedIO frontends — the subset that interacts with queue submission and
host access.

---

## `DmaStream<D>`

```rust
/// DMA storage with explicit synchronization.
/// The direction parameter `D` restricts permitted CPU access.
pub struct DmaStream<D: DmaDirection> { /* private */ }
```

**Direction type parameter.** `D` is one of the sealed direction types below.
The direction constrains which `alloc`/`map` constructors are available
and which `sync` methods the frontend must call.

---

## Direction types

```rust
/// Sealed trait implemented only by `ToDevice`, `FromDevice`, and
/// `FromAndToDevice`.
pub trait DmaDirection: private::Sealed {}

/// Host will read, CPU writes.  The frontend calls `sync_to_device`
/// before submission.
pub enum ToDevice {}
impl DmaDirection for ToDevice {}

/// Host will write, CPU reads.  The frontend calls `sync_from_device`
/// after completion.
pub enum FromDevice {}
impl DmaDirection for FromDevice {}

/// Either direction.  Both `sync_to_device` (before submission for
/// writes) and `sync_from_device` (after completion for reads) apply.
pub enum FromAndToDevice {}
impl DmaDirection for FromAndToDevice {}
```

---

## `DmaStream::alloc`

```rust
impl DmaStream<FromAndToDevice> {
    /// Allocates zero-initialized DMA storage.  Requires a CPU-writable
    /// direction (`FromAndToDevice` or `ToDevice`) because the allocator
    /// zeroes through CPU writes.
    ///
    /// # Context
    /// Sleepable.
    pub fn alloc(len: usize) -> Result<Arc<Self>, DmaError>;
}

impl DmaStream<ToDevice> {
    pub fn alloc(len: usize) -> Result<Arc<Self>, DmaError>;
}
```

**Not available for `FromDevice`** — a CPU-readable-only direction cannot
be zeroed by the CPU.

**Relationships.**
- The returned `Arc<DmaStream<D>>` or `Arc<DmaCoherent>` can be used as a
  buffer in `BlockRequest::Read`, `BlockRequest::Write`, or equivalent
  protocol request fields.

---

## `DmaStream::map`

```rust
impl<D: DmaDirection> DmaStream<D> {
    /// Takes ownership of an existing `USegment` — a contiguous run of
    /// untyped memory frames.  The frames are consumed; they can no
    /// longer be reused for other typed objects until this `DmaStream`
    /// is dropped.
    ///
    /// `coherent` only declares the caller's belief about coherence;
    /// vOSTD establishes the actual access properties regardless.
    ///
    /// Available for all direction types, including `FromDevice`.
    ///
    /// # Context
    /// Sleepable.  Interrupts must be enabled.
    pub fn map(
        segment: USegment,
        coherent: bool,
    ) -> Result<Arc<Self>, DmaError>;
}
```

**Relationships.**
- `USegment` comes from OSTD's untyped frame allocation.
- The returned `Arc<DmaStream<D>>` is used in protocol requests.

---

## `DmaStream::sync_to_device`

```rust
impl<D: DmaDirection> DmaStream<D> {
    /// Ensures CPU writes within `range` are visible to the device before
    /// a write submission.  Required for `ToDevice` and `FromAndToDevice`
    /// directions.
    ///
    /// Call before `try_submit` for `BlockRequest::Write`.
    ///
    /// # Context
    /// Sleepable.
    pub fn sync_to_device(&self, range: Range<usize>) -> Result<(), DmaError>;
}
```

**Not applicable to `FromDevice`** — the CPU never writes into that buffer.

---

## `DmaStream::sync_from_device`

```rust
impl<D: DmaDirection> DmaStream<D> {
    /// Ensures device writes within `range` are visible to the CPU after
    /// a read completion.  Required for `FromDevice` and `FromAndToDevice`
    /// directions.
    ///
    /// Call after `try_pop_completion` returns a successful read
    /// completion and before reading the bytes.
    ///
    /// # Context
    /// Sleepable.
    pub fn sync_from_device(
        &self,
        range: Range<usize>,
    ) -> Result<(), DmaError>;
}
```

**Not applicable to `ToDevice`** — the device never writes into that buffer.

---

## `DmaStream::reader` and `DmaStream::writer`

```rust
impl<D: DmaDirection> DmaStream<D> {
    /// Returns a `VmReader` for reading bytes from the buffer.
    /// Available for `FromDevice` and `FromAndToDevice` (after
    /// `sync_from_device`).
    pub fn reader(&self) -> Result<VmReader<'_>, DmaError>;

    /// Returns a `VmWriter` for writing bytes into the buffer.
    /// Available for `ToDevice` and `FromAndToDevice` (before
    /// `sync_to_device`).
    pub fn writer(&self) -> Result<VmWriter<'_>, DmaError>;
}
```

**Important.** `VmReader` and `VmWriter` provide byte-level access without
creating ordinary Rust references into DMA storage.
The host or device may concurrently access the same memory.

---

## `DmaCoherent`

```rust
/// DMA storage that does not require cache synchronization.
/// Both the CPU and device see the same bytes.
pub struct DmaCoherent { /* private */ }

impl DmaCoherent {
    /// # Context
    /// Sleepable.
    pub fn alloc(len: usize) -> Result<Arc<Self>, DmaError>;
}
```

**No `sync_to_device` or `sync_from_device` methods.**
Coherent storage does not need explicit synchronization.
`VmReader` and `VmWriter` are available in either access direction.

---

## `Slice<Arc<DmaStream>>`

```rust
/// A bounded byte range within a shared DMA buffer.
pub struct Slice<A: Deref<Target = DmaStream<D>>, D: DmaDirection> {
    /* private — Arc and range */
}

impl<A, D> Slice<A, D> {
    /// Creates a new `Slice` from an existing `Arc` and a byte range.
    /// Panics if `range` is out of bounds.
    ///
    /// Callers MUST validate externally supplied ranges before calling
    /// `new`.
    pub fn new(owner: A, range: Range<usize>) -> Self;

    /// Returns the byte range of this slice.
    pub fn range(&self) -> Range<usize>;
}
```

**Relationships.**
- The type already used by Asterinas BIO segments (`BioSegment`).
- A frontend with a `SubmittedBio` can extract its segments' `Slice`
  values directly.
- Passed in `BlockRequest::Read.buffers` and `BlockRequest::Write.buffers`.

---

## `DmaError`

```rust
pub enum DmaError {
    /// The requested range is out of bounds.
    InvalidRange,
    /// Allocation failed (insufficient memory).
    AllocFailed,
    /// The underlying memory access faulted.
    AccessFault,
}
```

---

## Direction and TypedIO operation compatibility

| Operation | Required host access | Compatible direction |
|---|---|---|
| `BlockRequest::Read` | Host writes into buffer | `FromDevice`, `FromAndToDevice`, `DmaCoherent` |
| `BlockRequest::Write` | Host reads from buffer | `ToDevice`, `FromAndToDevice`, `DmaCoherent` |

The framework checks this during admission.
A read submitted with a `ToDevice`-only buffer is rejected.