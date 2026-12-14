# Exchangeable Types

Not every Rust type can cross the kernelet–host boundary.
A reference (`&T`) points into memory whose lifetime the receiver cannot verify.
A `Vec<u8>` owns a heap allocation that exists only in the sender's allocator.
A `Box<dyn FnOnce()>` carries a function pointer the host cannot safely call.

The `Message` trait marks the types that *can* cross:
types whose values are self-contained, bounded in size, and safe to capture,
transmit, and receive without depending on the sender's memory, allocator,
or destructors.

## The `Message` trait

```rust
/// Marks a type whose generated or audited transfer satisfies the exchange contract.
///
/// # Safety
/// Implementations must satisfy the documented exchangeability requirements.
/// The schema must describe the transfer representation and resource hooks exactly.
pub unsafe trait Message: Sized + 'static {
    const SCHEMA: SchemaDigest;
}
```

`Message` is an **unsafe trait**.
Implementing it means the author asserts that the type satisfies every
exchangeability requirement listed below.
The trusted derive macro checks ordinary structs and enums recursively;
vOSTD supplies audited implementations for primitives, supported containers,
and resource handles.
Application and device code use the trait through safe APIs —
they derive it, never implement it by hand.

A type that implements `Message` is **exchangeable**:
the framework can transfer a value of that type between a kernelet instance
and the host without giving the receiver access to unretained memory
or depending on the sending instance to remain alive.

## The `Protocol` trait

A device protocol groups the three types that define its interface:

```rust
pub trait Protocol {
    type Config: Message;
    type Request: Message;
    type Reply: Message;
    const ID: ProtocolId;
}
```

| Associated type | Role |
|---|---|
| `Config` | Static device properties: capacity, block size, CID for vsock, feature flags. Obtained through `Device::config()` after discovery. |
| `Request` | Operations the frontend submits: `BlockRequest::Read`, `VsockRequest::SendControl`, etc. |
| `Reply` | Results the backend publishes after completion: `BlockReply { status }`, `VsockReply::Event(...)`, etc. |

A frontend calls `discover::<P>()` with a protocol type `P: Protocol`.
The host validates that `P::Config`, `P::Request`, and `P::Reply` have schemas
matching the attachment.
If the schemas do not match, discovery returns an error —
the frontend never receives a `Device<P>` whose types it cannot safely interpret.

Protocol definitions are safe Rust.
Adding a new device protocol requires no new unsafe code:
the `Message` derive macro and the common transfer support in vOSTD
handle cross-boundary transport for every protocol.

## Admission requirements

For a type to implement `Message`, it must satisfy five requirements.
Every field must satisfy them recursively — including fields of inactive enum
variants and generic type arguments used as fields.

| Requirement | Meaning |
|---|---|
| **Recursive admissibility** | Every field belongs to the supported set below. No field may contain a reference, trait object, `Vec`, `Box`, or other unsupported type, at any nesting depth. |
| **Bounded transfer** | The schema specifies a fixed maximum metadata size and container length. Transfer never follows an arbitrary object graph, allocates unbounded memory, or copies an unbounded number of elements. |
| **Independent lifetime** | The receiver owns its local value completely. Any external resource attached to the value (DMA buffer, pipe endpoint) has framework-managed retention — no sender-local reference, allocator, callback, or destructor is needed to use or retire the received value. |
| **Stable, valid capture** | Submission captures a valid typed value while its storage is live and protected from concurrent mutation. `bool` and `char` values must be valid; enum discriminants must name real variants. |
| **Compatible representation** | Generated transfer code preserves field values and type invariants, handles padding safely, and agrees on layout wherever it copies a representation directly. A schema digest alone does not prove compatibility — it signals agreement, not correctness. |

A type satisfying all five requirements can safely cross the boundary.
The `Message` trait is the contract that asserts this;
the derive macro and audited implementations are the proof.

## Supported types

The framework initially supports these types and compositions.
Any type not listed here cannot implement `Message` without audited extension.

| Type | Admission rule |
|---|---|
| Scalars: `()`, integers, floats, `bool`, `char` | Always exchangeable. Target-dependent widths such as `usize` are part of the compatibility check. |
| Structs, newtypes, enums, tuples, arrays | Every field or element is exchangeable. The type must not have a custom `Drop` implementation. Implementing `Copy` is allowed but not required. |
| `Option<T>`, `Result<T, E>` | Their contained types are exchangeable. The generated transfer preserves the active variant. |
| `BoundedVec<T>` | Elements are exchangeable; the schema fixes a maximum length. Only live elements transfer — no allocation pointer crosses the boundary. Ordinary `Vec`, `String`, `Box`, and arbitrary `Arc<T>` have no implementation. |
| Raw pointers `*const T`, `*mut T` (sized `T`) | Transfer only the opaque address. The pointee is neither traversed nor retained and need not be exchangeable. **No host access authority follows from the address.** Trusted adapters obtain buffer access through retained DMA resources, never by dereferencing a pointer field. |
| DMA resources: `DmaCoherent`, `DmaStream<D>`, their `Arc` forms, bounded `Slice` views | Permit request-scoped transfer from a kernelet to host-local access handles. They do not transfer DMA ownership into another kernelet or into replies. The `Arc` reference count and DMA representation do not cross the boundary. |
| Pipe endpoints: `Producer`, `Consumer` | Audited hooks move the producer or consumer role and retain the pipe storage. Endpoints are neither `Copy` nor `Clone`; transfer is rejected while a reservation is outstanding. |

### What is excluded — and why

| Type | Reason for exclusion |
|---|---|
| References (`&T`, `&mut T`) | Would let the receiver access memory whose lifetime has not been established. The sender could free the referent while the receiver still holds the reference. |
| `Vec<T>`, `String`, `Box<T>` | Own heap allocations that exist only in the sender's allocator. The pointer cannot be meaningfully transferred. |
| `Arc<T>` (except for recognized DMA types) | Points to a shared allocation whose reference count lives in the sender. Transferred `Arc` clones would corrupt the shared count. DMA `Arc` types are the explicit, audited exception. |
| Trait objects (`dyn Trait`) | Contain vtable pointers tied to the sender's code. The host cannot call them safely. |
| Function pointers | The host cannot safely call code compiled into the kernelet image. |
| Unions, `MaybeUninit<T>` | No sound way to determine which variant is active or transfer the representation without constructing invalid Rust values. |
| Interior-mutable types (examples include `Cell`, `Mutex`, `Atomic*`) | Allow mutation through shared references, violating the stable-capture requirement. |
| Types with custom `Drop` | The destructor would need to run in the sender, but the sender may no longer exist. |

Wrapping an unsupported type in a `Copy` or `#[repr(C)]` struct does not
make it admissible — the inner type is still checked recursively.

## Examples

**Exchangeable — direct-copy candidate:**
```rust
#[repr(C)]
#[derive(Clone, Copy, Message)]
struct ReadRange {
    sector: u64,
    bytes: u64,
}
```
Every field is a scalar. The type is `Copy`, has `#[repr(C)]`, and after the
macro verifies no uninitialized padding, the transfer can copy the value
directly without field-by-field processing.

**Exchangeable — resource-bearing:**
```rust
#[derive(Message)]
struct ReadRequest {
    range: ReadRange,
    destination: Slice<Arc<DmaStream>>,
}
```
The `range` field can be copied directly.
The `destination` field is a DMA resource —
trusted hooks retain the allocation, validate the range, and construct a
host-local access handle.
The frontend's `Arc` pointer and reference count never cross the boundary.

**Not exchangeable:**
```rust
#[repr(C)]
#[derive(Clone, Copy)]
struct Borrowed<'a> {
    bytes: &'a [u8],
}
// Cannot derive Message — the reference field has no implementation.
```

**A complete protocol declaration:**
```rust
pub struct BlockProtocol;

impl Protocol for BlockProtocol {
    type Config = BlockConfig;
    type Request = BlockRequest;
    type Reply = BlockReply;
    const ID: ProtocolId = BLOCK_PROTOCOL_ID;
}
```
`BlockConfig`, `BlockRequest`, and `BlockReply` each derive `Message`.
`BLOCK_PROTOCOL_ID` is a constant identifying this protocol across builds
and kernelet instances.

## What's next

[Transfer and representation](transfer.md) explains how the framework captures
and transmits `Message` values — which types can be copied directly,
how resource hooks retain DMA buffers and pipe endpoints,
and what schema digests actually check.