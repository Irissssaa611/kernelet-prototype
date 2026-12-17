# DMA Buffers

OSTD already provides the buffer abstractions that Asterinas uses for
device I/O.
TypedIO reuses these directly, adding trusted retention inside vOSTD and
the host framework rather than inventing new buffer types.

## Buffer types

TypedIO supports two DMA buffer families from OSTD.

**`DmaCoherent`** — storage that does not need explicit cache synchronization.
Both the CPU and the device see the same bytes.
Suitable when the hardware guarantees cache coherence for the target
device and access path.

**`DmaStream<D>`** — storage that requires explicit synchronization before
the device reads (`sync_to_device`) or after the device writes
(`sync_from_device`).
The type parameter `D` is a sealed direction marker that restricts which
CPU access and synchronization operations are permitted:

| Direction | CPU can write? | CPU can read? | `sync_to_device`? | `sync_from_device`? | TypedIO use |
|---|---|---|---|---|---|
| `ToDevice` | Yes | No | Required before device reads | Not applicable | Frontend writes (block write, vsock send) |
| `FromDevice` | No | Yes (after sync) | Not applicable | Required after device writes | Frontend reads (block read, vsock receive) |
| `FromAndToDevice` | Yes | Yes (after sync) | Required before device reads | Required after device writes | Bidirectional buffers |

The direction types are sealed — only OSTD can implement them.
This prevents a frontend from declaring a buffer host-writable and then
reading stale CPU-cache data through it.

The `alloc` constructor requires a CPU-writable direction (`ToDevice` or
`FromAndToDevice`) because it zeroes the allocation through CPU writes.
`map` can use any direction, including `FromDevice`, because it takes
ownership of existing storage whose contents it does not need to initialize.

**`Slice<Arc<DmaStream>>`** describes a bounded byte range within a shared
DMA buffer, retaining a reference-counted share of the underlying allocation.
This is the type already held by Asterinas BIO segments.
A frontend that already has a `SubmittedBio` can extract its segments'
`Slice<Arc<DmaStream>>` values directly — no new allocation, no conversion.

## Buffer preparation

A frontend acquires DMA storage through `alloc` or `map`.

```rust
// Allocate new coherent storage.
let coherent = Arc::new(DmaCoherent::alloc(4096)?);

// Allocate new streaming storage (writable by CPU, so ToDevice or
// FromAndToDevice).
let stream = Arc::new(DmaStream::<FromAndToDevice>::alloc(4096)?);

// Map existing untyped frames into a DMA buffer.
// `usegment` is a contiguous run of untyped memory frames —
// bytes that may change through userspace or devices,
// not typed kernel objects.
let mapped = Arc::new(DmaStream::<FromDevice>::map(usegment, true)?);
```

`map` takes a `USegment` — a range of untyped frames.
An untyped frame has no Rust type; it is raw memory, not a kernel object.
Mapping it as a DMA buffer consumes the frames:
they are now typed as DMA storage and cannot be reused for other typed
objects until the `DmaStream` is dropped.
The boolean argument declares whether the caller believes the storage is
cache-coherent; vOSTD establishes the actual access properties regardless
of the caller's belief.

Preparation registers the storage with the host framework and stores the
registration identity privately inside the DMA object.
The frontend never sees the host's resource identifier.

Buffers may be prepared in a sleepable context —
preparation may allocate, may fault in pages, and must run with interrupts
enabled.
Drivers prepare buffers before entering the non-sleeping submission path.

## Buffer access from the frontend

DMA buffers expose byte access through `VmReader` and `VmWriter`.
These are bounded accessors — they permit reading or writing bytes without
creating an ordinary Rust reference to the buffer contents.
This is necessary because the host or a device may concurrently access
the same memory, which ordinary Rust references do not permit.

For a read operation, the frontend calls `sync_from_device` after completion
and before reading the result bytes.
For a write operation, the frontend calls `sync_to_device` before submission.
Coherent buffers omit these calls.

```rust
// After a block read completes successfully:
dma.sync_from_device(0..4096)?;
let mut reader = dma.reader()?;
// Read the bytes through reader — no ordinary &[u8] into DMA storage.
```

## Direction and TypedIO operations

The operation type determines which host access is required,
and the buffer direction must permit it:

| Operation | Host access required | Buffer direction must allow |
|---|---|---|
| `BlockRequest::Read` | Host writes data into buffer | CPU reads after sync: `FromDevice` or `FromAndToDevice` |
| `BlockRequest::Write` | Host reads data from buffer | CPU writes before sync: `ToDevice` or `FromAndToDevice` |

The framework checks the operation's requirements against the buffer's
declared direction during admission.
A read request submitted with a `ToDevice`-only buffer is rejected —
the host cannot write into storage that only permits CPU writes.

Bidirectional buffers (`FromAndToDevice`, `DmaCoherent`) support either
operation.
The block protocol uses `Slice<Arc<DmaStream>>` (with the default
`FromAndToDevice` direction) to preserve the existing Asterinas block
interface without converting buffers into direction-specific wrappers.

## Host access to retained buffers

After admission, the backend receives host-local buffer handles —
`HostBuffer` for each DMA range — not the frontend's `Slice<Arc<DmaStream>>`.
These handles provide bounded opaque-byte-copy operations:

- The backend can copy bytes *from* a write buffer into a Linux `bio`.
- The backend can copy bytes *into* a read buffer from a completed Linux `bio`.
- The backend cannot obtain a Rust slice (`&[u8]`) into the kernelet's DMA
  storage.
- The backend cannot dereference the buffer's physical address.

The opaque copy uses an assembly routine that accesses concurrently mutable
bytes without creating Rust references to them.
The compiler cannot replace these accesses with ordinary loads and stores
that assume Rust's aliasing rules hold.

The copy is bounded by the retained range.
The backend cannot read beyond the submitted buffer length or write past
the declared range.

**Bounce buffers.**
If the Linux target cannot safely access the DMA storage directly —
for example, a storage stack that assumes exclusive ownership of its buffer
pages — the trusted Linux wrapper allocates a private bounce buffer,
copies data in or out, and completes the bounce copy before retirement.
The bounce copy is the adapter's responsibility, not the framework's,
and the extra copy is charged to the backend's performance budget,
not silently absorbed.

Direct hardware DMA through the retained buffer is allowed only for targets
whose entire data path has been audited for compatibility with concurrent
CPU access through the opaque-copy model.
Other targets use bounce buffers.

## What does not belong here

- How buffers are retained by the framework and retired after completion:
  [Lifetime and resource bounds](lifetime-and-bounds.md).
- Exact type signatures and error variants for DMA allocation, mapping,
  and synchronization: [Interface specifications](../interface-spec/README.md).

## What's next

[Lifetime and resource bounds](lifetime-and-bounds.md) covers the dual
retention mechanism, the request-lifetime state machine, per-instance and
host-wide resource limits, and what happens when a kernelet dies with
outstanding I/O.