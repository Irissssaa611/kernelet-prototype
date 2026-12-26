# Protocols and messages

A **protocol** defines a device’s configuration, requests, and replies. Both drivers compile that definition, but each build creates and destroys its own Rust values. `Protocol` groups the three message types; `Message` defines their transfer representation and conversion contract.

The `typed_io` core crate has mutually exclusive `image` and `host` Cargo features. The image half depends on vOSTD; the host half has no vOSTD DMA types. The common part supplies fixed-width scalars, bounded containers, and resource type names. Protocol crates compose them into device-specific messages. With neither feature enabled, common tests use empty transfer contexts and omit resource implementations.

A type is **exchangeable** when its validated wire form lets the receiver construct an owned value without borrowing sender-local Rust state. Audited implementations cover leaves and containers. The trusted `#[derive(Message)]` generates implementations for protocol structs and enums and works in the protocol crate under `#![forbid(unsafe_code)]`. Handwriting the unsafe trait implementation is outside safe protocol code.

<div class="background">

**Rust: type layout.** An application binary interface (ABI) fixes representation across separately compiled code. Rust may reorder struct fields and choose enum representations. `#[repr(C)]` fixes a struct’s layout according to the target C ABI but does not change nested field representations. TypedIO therefore converts every field recursively instead of copying ordinary Rust objects across builds.

</div>

Message wires have C layout, alignment one, no padding, and no invalid bit patterns. Fixed-width integers become little-endian byte arrays. This differs from the naturally aligned C-layout service records in `typedio/core/src/abi.rs`. The implemented service ABI targets x86-64; matching endovisor and image builds are required.

*Unchanged from `typedio/core/src/message.rs` (`Message`, `Protocol`).*

```rust
pub unsafe trait Message: Sized + 'static {
    type Wire: Copy + 'static;
    const DIGEST: TypeDigest;
    fn encode(&self, cx: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError>;
    fn decode(wire: &Self::Wire, cx: &mut DecodeCx<'_>) -> Result<Self, TransferError>;
}

pub trait Protocol: 'static {
    type Config: Message;
    type Request: Message;
    type Reply: Message;
    const ID: ProtocolId;
}
```

`TypeDigest` and `ProtocolId` are `u64` aliases. `EncodeCx` and `DecodeCx` select the active half’s transfer context. `TransferError` distinguishes `Invalid`, `WouldBlock`, `NoMemory`, `Unsupported`, and `Fault`. Encoders initialize every byte; decoders validate semantic constraints before constructing a message. Zero is a valid wire bit pattern but need not decode into a valid message. Attachment construction and image queue opening assert that each applicable wire form fits the 4096-byte `MAX_WIRE_SIZE`.

The derive emits a public, `#[doc(hidden)]` `<Type>Wire` record (for example, `VsockConfigWire`) with a four-byte little-endian `tag` followed by field wires named `v<variant-index>_f<field-index>`. Structs use tag zero. Enums use declaration-order tags starting at zero and store the fields of *all* variants in declaration order, without a union. Encoding zeros inactive fields; decoding visits only the selected variant. This representation spends space to avoid union access and uninitialized padding.

`DIGEST` uses const FNV-1a 64 over the type name, kind, field/variant names and shapes, declaration order, child digests, and wire size/alignment. Names are length-prefixed. Digests detect definition mismatches; they do not authenticate a peer or prove semantic compatibility. Changes to generator behavior or resource hooks still require rebuilding both sides together.

## Exchangeable message types

| Type | Representation and checks |
|---|---|
| `u8` through `u64`, `i8` through `i64` | Little-endian fixed-width bytes |
| `bool`, `()` | A checked zero/one byte; an empty wire for unit |
| `[T; N]` | `N` consecutive element wires |
| `Option<T>` | One-byte presence flag followed by the inline payload |
| `BoundedVec<T, N>` | Four-byte length and `N` inline element wires; length must fit |
| Structs and enums | Derived records with a validated tag |
| `KletBuf<Readable>` / `KletBuf<Writable>` | Image-request buffer descriptors resolved into host page leases |
| `Producer` / `Consumer` | Host-reply pipe-role identifiers |

`BoundedVec` stores elements inline and needs no allocation for the container during decoding. It dereferences to a slice and supports fallible conversion from arrays and `Vec`. Unused wire entries are zeroed; only the live prefix is decoded. A decode failure drops already constructed values, including provisional resource acquisitions.

The derive rejects unbounded containers, references, pointers, explicit enum discriminants, generic message declarations, and unsupported primitive types such as `usize`, floats, and `char`. Arrays, `Option`, `BoundedVec`, and `KletBuf` compose supported types. An outer `repr(C)` or `Copy` annotation does not make arbitrary fields transferable.

Configuration is encoded once with an empty host context and stored for replay. A buffer cannot encode on the host; an endpoint cannot encode without a destination instance. Those hooks reject resource-bearing configurations during attachment construction. Buffers transfer only from image requests to the host; endpoints transfer only from host replies to the image. An endpoint with an active reservation cannot transfer.

**Current limitation.** `Message` does not express transfer direction in its type bounds. The framework does not inspect every possible request/reply variant when admitting a protocol. Unsupported resource compositions fail when that value is encoded or decoded. The two shipped protocols obey the supported directions.

## Transfer representation

Request transfer has a synchronous acceptance boundary:

1. The image preflights resource counts and page limits, reserves a tag credit, and encodes while borrowing the request. Buffer fields reserve free slots containing independent frame references, labeled with a non-reused image transaction number.
2. `SUBMIT` copies the exact wire size into a preallocated host snapshot. The host reserves a request record, validates the snapshot, and acquires provisional resources. The original image pointer is not retained.
3. Failure releases provisional host leases without publishing returns. Image rollback removes only slots belonging to that transaction and returns the original request. Rejected work has no completion.
4. Acceptance commits the leases and request sequence before inline dispatch. On success the image commits its encoding context and drops the original request. Host completion or buffer return may already have occurred.

Transaction numbers distinguish rollback ownership from later slot reuse. Returned frames are removed under the image queue lock and dropped after unlocking. No image-local allocator, owner, or destructor crosses the service boundary.

*Unchanged from `typedio/core/src/abi.rs` (`BufferDescriptor`). These fields describe the buffer wire’s 24 little-endian bytes; the message implementation uses `[u8; 24]`.*

```rust
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct BufferDescriptor {
    pub paddr: u64,
    pub len: u64,
    pub slot: u32,
    pub access: u32,
}
```

`paddr` names the first byte in the sandbox grant address space, not a Linux physical or hardware DMA address. `access` is 1 for host-readable bytes or 2 for host-writable bytes. The host validates the descriptor against the selected buffer type and resolves every covered data page. Adjacent sandbox pages need not be adjacent Linux pages. [Buffer slots](kernelet-buffers.md#buffer-slots) describes retention and return.

Replies reverse the scalar conversion. Endpoint encoding registers provisional identifiers in the destination instance and transfers role ownership without closing the role when the original reply is dropped. The identifiers become usable only after a successful `POP` output copy. Failed encoding removes provisional registrations, resets affected pipes, drops the reply, and publishes `RequestError::Transfer` in the reserved completion slot. Closing a queue also disposes of unread endpoint-bearing replies. This is terminal delivery failure, not restoration of an endpoint for retry by the backend.

`POP` copies before consuming any records. A failed output copy leaves the completion, return records, and provisional endpoint ownership available for retry; the caller ignores all partially copied output. The image’s ordinary reply decoder constructs local endpoint handles; closed-queue cleanup uses discard decoding that closes endpoint IDs without allocating handles.

Typed transfers still perform field conversion, metadata copies, validation, and resource retention. Payload bytes stay outside the wire representation and follow the buffer or pipe access contract. The [service interface](requests-and-completions.md#the-imagehost-service-interface) fixes the capture and acknowledgement boundaries.
