# Protocols and messages

A **protocol** defines a device’s configuration, requests and replies. Both drivers compile that definition, but each build creates and destroys its own Rust values. `Protocol` groups the three message types; `Message` defines their transfer representation and conversion contract.

The proposed `typed_io` core crate has an image half and a host half, selected by mutually exclusive Cargo features. Its image half depends on vOSTD. The common part supplies scalars, containers and the names of resource types; protocol crates compose them into device-specific structs and enums. The host build has no vOSTD DMA types. It receives a [`KletBuf`](kernelet-buffers.md) with a host page lease, not a DMA object from the image. With neither feature enabled, common-part tests use empty transfer contexts and omit resources.

A type is **exchangeable** when its validated wire form lets the receiver construct an owned value without borrowing sender-local Rust state. Audited implementations cover the supported leaves and containers. A trusted `#[derive(Message)]` generates implementations for protocol structs and enums. Safe protocol code cannot handwrite the unsafe trait implementation.

<div class="background">

**Rust: type layout.** An application binary interface (ABI) fixes representation across separately compiled code. Rust may reorder ordinary struct fields and choose an enum’s representation. `#[repr(C)]` fixes struct layout according to the target C ABI, but does not change the representations of nested fields. A generated wire struct must therefore use each field’s wire type recursively. A Rust enum is not copied directly merely because it has an explicit discriminant type.

</div>

The initial build uses the x86-64 target ABI and matching data layouts on both sides. The actual target ABI, byte order and alignment rules must agree; the processor name alone is insufficient. Generated structs use `#[repr(C)]` and declaration-order fields. Generated enums use a `u32` tag and a C-layout payload representation, such as a union of C-layout variant structs. The generator must assign and validate tags consistently in both builds. A union-free representation is acceptable when needed for compilation under `forbid(unsafe_code)`; that representation must be identical in both builds. Padding is never a field or a source of authority.

*Proposed type contracts. `TypeDigest` is a 64-bit definition digest. `ProtocolId` identifies a protocol in the shared ABI. `EncodeCx` and `DecodeCx` are concrete transfer contexts selected by the enabled half; `TransferError` reports invalid data, unsupported resource transfer or exhausted transfer capacity.*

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

The unsafe contract requires `Wire` to have a fixed C layout, contain no owning pointers, and admit zero as a valid wire representation. Zero need not decode into a valid message. Every decoder validates tags, Boolean bytes, lengths, option flags and resource descriptors before constructing Rust values. Each protocol has compile-time assertions that all three wire forms fit `MAX_WIRE_SIZE`, which is 4096 bytes. Wire capture storage and resource metadata must be bounded before acceptance; a large fixed Rust type alone is not an adequate resource bound.

`DIGEST` is computed in const context with FNV-1a 64 over a canonical description: the type’s name and kind, field and variant names in order, field-type digests, and the wire type’s size and alignment. This is a mismatch check, not authentication or proof of semantic compatibility. The canonical encoding and tag assignment must be shared by both builds; the initial interface does not promise compatibility between independently revised generators or resource hooks.

## Exchangeable message types

The initial supported set is deliberately small.

| Type | Wire and validation contract |
|---|---|
| `u8` through `u64`, `i8` through `i64`, `bool`, `()` | Fixed-width data; decode a Boolean only after checking its byte is zero or one. |
| `[T; N]` | `N` inline wire elements; each element implements `Message`. |
| `Option<T>` | An explicit presence flag and inline wire payload; decode the payload only when present. |
| `BoundedVec<T, N>` | A `u32` length and `[T::Wire; N]`; validate `len <= N`, decode the live prefix, and zero unused slots when encoding. |
| Named, tuple and unit structs; enums with unit, tuple or struct variants | Generated wire types recursively contain only supported wire fields. |
| `KletBuf<Readable>` and `KletBuf<Writable>` | A bounded buffer descriptor, accepted only from image requests; decoding acquires page references. |
| `Producer` and `Consumer` | A pipe endpoint identifier; transfer moves the role through audited endpoint registration. |

`BoundedVec` dereferences to a slice and accepts fallible conversion from arrays and `Vec`. Conversion rejects a length above its const bound. That bound is separate from an attachment’s possibly smaller limit. All wire slots are initialized; inactive slots are not uninitialized Rust values. Partial decoding failure drops decoded values and rolls back their provisional resource acquisitions.

The derive rejects `usize`, pointers, references, `Vec`, `String` and arbitrary generic parameters. Floats, `char`, function pointers, interior-mutable types and other unlisted leaves are unsupported. Protocol authors use fixed-width integer identifiers for correlation, not pointer fields. A `Copy` annotation or an outer `repr(C)` does not make an unsupported field transferable.

Configuration must be resource-free and replayable: discovery can fetch it repeatedly without transferring an endpoint or reserving a buffer. The initial buffer hooks support only image-to-host requests. Pipe endpoints may move in replies, including Vsock establishment events. An endpoint with a live or forgotten reservation cannot transfer. Resource hooks must reject unsupported directions and unwind partial preparation before acceptance. `Message` alone does not express these restrictions in its type bounds; the implementation still needs a protocol-admission check that rejects unsupported compositions before exposing an attachment. The initial protocol definitions must obey these restrictions even before that check exists.

Host messages and their resources must support transfer between host execution contexts. The supported resource implementations provide `Send`; `AcceptedRequest` cannot acquire that property merely by hiding a non-`Send` field. Macro output, including any generated unsafe implementation or union access, is trusted and must compile in protocol crates with `#![forbid(unsafe_code)]`.

## Transfer representation

Transfer is a transaction with a synchronous acceptance boundary:

1. The image half calls `encode` while borrowing the original request. Each buffer field reserves a free queue slot and stores a clone of its frame references there. The wire form carries only its sandbox address, length, access and slot number. The original request remains intact.
2. One `SUBMIT` service copies the bounded wire bytes into host-private storage. The host decodes only that snapshot, validates every field and acquires every resource. It checks the attachment, queue state, limits and completion credit before committing acceptance.
3. A failure rolls back both sides’ provisional reservations. Host page references acquired during decoding are dropped without publishing ordinary buffer returns. The image invokes `EncodeCx::rollback()` and returns the original request to its caller. There is no completion for rejected work.
4. Acceptance commits the request record and leases before dispatch. The host calls `Backend::handle` inline on the submitting carrier with no framework lock held. The image drops its original request after the service reports acceptance. Completion or buffer return may already have happened by then.

The image must keep provisional slot ownership stable across the service response. A return arriving during submission cannot make that slot available to another encoder before the first transaction has committed. No host code retains the pointer to the input wire storage after capture.

*Proposed buffer wire descriptor, shared by read and write requests. `paddr` is the sandbox physical address of the first byte; it is neither a host physical address nor a hardware DMA address.*

```rust
#[repr(C)]
#[derive(Clone, Copy)]
struct BufferWire {
    paddr: u64,
    len: u64,
    slot: u32,
    access: u32,
}
```

A block request’s generated form combines a `u32` operation tag with a payload containing the sector and a bounded list of these descriptors; `Flush` has no buffers. The exact generated variant layout and numeric tags belong in the shared implementation. The design does not yet assign their binary values. Decoding resolves each covered grant data page and takes a Linux page reference under synchronization with reclaim; adjacent sandbox addresses need not name adjacent Linux pages. [Buffer slots](kernelet-buffers.md#buffer-slots) specifies that retention.

Replies use the reverse conversion. Host `encode` provisionally registers transferred pipe endpoints for the destination instance; image `decode` constructs image endpoints from validated identifiers. Successful transfer must leave exactly one owner of each role: dropping the sender’s original value must not close the transferred endpoint. Rollback must preserve the original endpoint and its notification ownership. The resource hook must enforce these rules even though `encode` borrows its input. If reply encoding fails, `Completer::finish` consumes the reply, rolls back endpoint registrations, drops its resources and publishes `RequestError::ReplyTransfer` in the already reserved completion slot. It does not return a failure to the backend or strand the request. Configuration has no resource hooks and is stored as an immutable wire value at attachment construction.

Transfer uses a fixed-layout representation rather than a variable-length byte codec. Field conversion, validation, metadata copies and resource retention still cost work. Copy routines must not interpret padding or expose uninitialized padding as a Rust byte slice. The [host service interface](requests-and-completions.md#the-imagehost-service-interface) defines the capture boundary; mutable payload stays outside the wire form and follows the buffer or pipe access contract.
