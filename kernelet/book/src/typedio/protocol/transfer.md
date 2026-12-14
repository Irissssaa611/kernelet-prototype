# Transfer and Representation

The `Message` trait determines *whether* a type can cross the boundary.
This document explains *how* values are captured from the sender,
transmitted to the receiver, and validated on arrival.

TypedIO transfer is not serialization.
A `u64` does not become a sequence of bytes that the receiver parses.
Transfer means the framework copies the value's metadata into host-owned
storage, runs resource hooks for any attached DMA buffers or pipe endpoints,
and constructs a receiver-side value whose fields are safe to access.

## Two transfer paths

The framework chooses between two paths for each field, depending on the
field type:

| Path | Applies to | What happens |
|---|---|---|
| **Direct copy** | `Copy` types with a verified layout and no resource fields | The field's bytes are copied as a unit. No per-field processing, no hooks. |
| **Generated field transfer** | All other exchangeable types | The macro-generated transfer code processes each field: scalars are copied, resource fields run their retention hooks, containers transfer elements into receiver-side storage. |

The direct-copy path is an optimization, not a semantic difference.
A `u64` field that qualifies for direct copy produces the same receiver-side
value as one transferred field by field — it just costs fewer CPU instructions.

**What direct copy requires.**
A type qualifies for the direct-copy path only when:
- It implements `Copy`.
- Its layout is verified to be identical on both sides (same size, same
  alignment, same field offsets, same enum-discriminant representation).
- It has no uninitialized padding bytes.
- It has no fields that require resource-transfer hooks (DMA, pipes).

`#[repr(C)]` alone does not establish these conditions.
It specifies a layout convention but permits padding, does not constrain
nested-field representation, and says nothing about resource hooks.
The derive macro performs the actual checks.

**When generated transfer is used.**
Types that carry DMA buffers or pipe endpoints always use generated transfer,
even when their scalar fields could be copied directly.
The transfer code processes each field in order:
- Scalar fields are copied.
- DMA fields run a trusted hook that records the buffer's identity, validates
  the range and direction, retains the local `Arc`, and constructs a host-local
  access handle.
- Pipe endpoint fields run a hook that moves the producer or consumer role and
  checks that no reservation is outstanding.
- Bounded containers (`BoundedVec<T>`) allocate receiver-side storage of the
  declared capacity, transfer each element, and record the live length.

The `Arc` pointer, reference count, and internal DMA representation never
cross the boundary.
The receiver sees only the host-local handle — a capability to perform
bounded byte copies within the retained range.

## What crosses the boundary

A submitted request value is processed into two pieces that travel separately:

**Metadata** — the operation description and resource identifiers.
Copied into preallocated host-owned storage during submission.
The submission is synchronous and bounded:
the host records the captured value and releases any caller-argument references;
no pointer to the frontend's stack or heap persists after `try_submit` returns.

**Payload** — the actual I/O data in DMA buffers and pipe storage.
Stays in its original allocation, which is now retained by two independent
records: a vOSTD pending reference (prevents local frame reuse) and a host
lease (prevents grant teardown).
The host never copies payload into a separate buffer unless the Linux target
requires a bounce buffer — and that copy is the adapter's responsibility,
not the framework's.

## Schema digests

A **schema** describes a type's structure for transfer:
its fields, variants, concrete type arguments, and size limits.
A **schema digest** is a hash of that description.

When a frontend calls `discover::<P>()`, the host compares the frontend's
schema digests for `P::Config`, `P::Request`, and `P::Reply` against the
backend's digests registered at attachment time.
A mismatch means the two sides compiled different versions of the protocol
types, and discovery returns an error.

Schema agreement is a **compatibility check**, not a security boundary.
If the digests match, the framework still validates every resource handle
at runtime — owning instance, generation, range, direction, quotas.
A matching digest signals that the two sides agree on the type structure,
which is a necessary condition for transfer to succeed, but the runtime
checks still enforce the security properties.

The schema covers:
- The type's concrete Rust definition (fields, variants, discriminants).
- Concrete generic instantiations (e.g., `BoundedVec<Slice<Arc<DmaStream>>>`,
  not just `BoundedVec<T>`).
- Size limits for bounded containers.
- Target-dependent properties that affect layout (`usize` width,
  `Option<NonZeroU64>` representation).
- For direct-copy candidates: the verified layout (size, alignment, offsets,
  padding status).

Schema digests are derived from types, not written by hand.
Adding a field to a request type automatically changes its digest;
the two sides will disagree at discovery until both are rebuilt.

## Host-local message views

The `Message` derive macro generates two views of each protocol type:
the original Rust type used by the frontend, and a **host-local companion**
type used by the backend.

For `BlockRequest::Read { sector: u64, buffers: BoundedVec<Slice<Arc<DmaStream>>> }`,
the host-local view is `host::BlockRequest::Read { sector: u64, buffers: BoundedVec<HostBuffer> }`.
`HostBuffer` is a framework handle providing bounded opaque byte-copy
operations into the retained DMA range.
It is not a Rust slice, not a raw pointer, and not a `VmReader` —
it is a capability scoped to this request.

The host-local type is generated from the same protocol definition as the
frontend type.
One shared source file, two views — the frontend sees DMA owners,
the backend sees access handles with the same structure.

```rust
// Shared protocol definition (compiled by both sides).
#[derive(Message)]
pub enum BlockRequest {
    Read {
        sector: u64,
        buffers: BoundedVec<Slice<Arc<DmaStream>>>,
        // Frontend view: owned DMA ranges, Arc counted.
        // Host view:     BoundedVec<HostBuffer>, bounded copy access.
    },
    Write { /* ... */ },
    Flush,
}
```

The generation is handled by the `Message` derive macro, which is part of
the TCB.
Neither the frontend author nor the backend author writes the host-local
type or the transfer code by hand.

## Validation on arrival

Before the host dispatches a request to the backend, the framework validates
every resource-bearing field against the attachment:

1. **Instance identity.** The DMA buffer belongs to the same kernelet that
   submitted the request.
2. **Generation.** The buffer and device handles are from the current
   attachment generation, not a stale generation that was removed and replaced.
3. **Range and direction.** The buffer range is within the allocation bounds.
   A `Read` operation requires the buffer to permit host write access
   (corresponding to `DmaStream<FromDevice>` or `FromAndToDevice`).
4. **Quota.** The request does not exceed the kernelet's per-instance or
   host-wide limits on DMA retention, request slots, or completion records.

Validation failure returns the intact request through the rejection path —
the framework rolls back any provisional retention before informing the
frontend.
Validation success records the host-side lease and dispatches the request.

## What's next

[Discovery and configuration](discovery.md) explains how frontends find
devices, inspect their configurations, and open queues — the steps that
happen before the first `try_submit`.