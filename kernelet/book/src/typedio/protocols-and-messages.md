# Protocols and messages

The frontend and backend need to agree on operations without sharing heap ownership or assuming that objects owned by a kernelet instance remain valid after that instance terminates. They are also [built separately](where-the-backend-lives.md), so they cannot assume that they lay out a Rust type alike. `Protocol` groups a device's configuration, request, and reply types; each must implement `Message` so the framework can transfer it safely. Both builds compile the same protocol crate; private fields restrict construction and access, not knowledge of the type.

A protocol crate can name only types that exist in both builds. Everything that a message may contain is therefore defined in one place, the **TypedIO core crate**, `typed_io`: the `Message` and `Protocol` traits, the implementations for primitive types, `BoundedVec`, the buffer type [`KletBuf`](kernelet-buffers.md), and the pipe endpoints. Both builds compile this crate from one source. Its resource types have a part specific to each side, selected at build time: the image side belongs to vOSTD’s trusted code, and the host side to the host framework. A protocol crate depends on `typed_io` alone, so it compiles unchanged for both sides. vOSTD’s own types, such as `DmaStream`, exist only in the image and cannot appear in a message.

A type is **exchangeable** in TypedIO when the framework can transfer its value between a kernelet instance and the host, or between instances, under three conditions:
1. Safe receiver code gains no access to unretained memory.
2. Nothing on the receiving side depends on the sending instance to run cleanup.
3. And nothing depends on two builds laying out a Rust type alike, because Rust gives its ordinary structs and enums no stable layout.

The proposed unsafe trait `Message` marks the exchangeable types. Because the trait is unsafe, safe driver code cannot implement it by hand. A type becomes exchangeable in one of two ways:

- **Audited leaf implementations.** The core crate implements `Message` for primitives, for supported containers, and for its resource types, `KletBuf` and the pipe endpoints. Each resource’s audited hooks specify its permitted transfer directions.
- **The derive macro.** The trusted `#[derive(Message)]` macro implements the trait for a struct or enum in protocol code, provided that every field is itself exchangeable. It also generates the type’s wire form.

Application and device code use the trait only through safe APIs.

<div class="background">

**Rust: type layout.** An application binary interface (*ABI*) specifies how separately compiled components represent and pass data. Rust specifies no ABI for its ordinary types: the compiler may reorder a struct’s fields and choose how an enum records its variant, and two builds need not choose alike. The attribute `#[repr(C)]` requests instead the layout that C prescribes for the processor architecture, which is fixed. An enum with an explicit tag type, such as `#[repr(u8)]`, also has a fixed layout: the tag, followed by the fields of the active variant laid out as in C. These chapters call both a *C layout*. See Rust’s [layout rules](https://doc.rust-lang.org/reference/type-layout.html).

</div>

Each message type has two forms:

| Form | For a block read | Where it exists |
|---|---|---|
| **Rust form**: the type that the protocol defines, which the frontend and the backend both use | `BlockRequest`, whose buffers are `KletBuf` values | On each side, in the layout that its own build chose |
| **Wire form**: a C-layout type derived from the Rust form | The same variants, with each buffer replaced by a descriptor of its range | Crossing the boundary |

The sending side converts a value to its wire form, and the receiving side converts it back. For a plain type such as `u64`, the two forms are one type. A resource type such as `KletBuf` is the one place where the two sides differ beneath a shared name: in the kernelet it holds a reference to a DMA object, and in the host it owns a lease on the storage that holds the bytes. A reply or a configuration passes through the same forms in the opposite direction.

*Proposed type contracts. The generated wire forms and conversions are omitted.*

```rust
/// A type whose values TypedIO can transfer across the kernelet–host boundary.
///
/// # Safety
///
/// An implementation must satisfy the exchange contract described below.
/// `Wire` must have a C layout, and `DIGEST` must change with the definition.
pub unsafe trait Message: Sized + 'static {
    /// The C-layout form in which a value of `Self` crosses the boundary.
    type Wire: Sized + 'static;

    /// Identifies the definition and wire layout of `Self`.
    const DIGEST: TypeDigest;
}

/// Groups a device's configuration, request, and reply types.
pub trait Protocol {
    type Config: Message;
    type Request: Message;
    type Reply: Message;
    const ID: ProtocolId;
}
```

The derive macro computes `DIGEST` at compile time from three inputs: the type’s definition, the size and alignment of its wire form, and the digests of its field types. Two builds of the same definitions compute equal digests, provided that both compile for the same processor architecture, such as x86-64, and therefore follow the same C layout rules. The build profile, debug or release, does not affect a digest, because it does not affect a C layout. A changed field, variant, or length limit yields a different one. A digest identifies a definition; it does not show that a particular message is valid or authorized.

A device protocol is declared by implementing `Protocol` for a marker type.

*Proposed block protocol declaration. `BlockConfig` and `BLOCK_PROTOCOL_ID` belong to the shared definition; request and reply types appear in the [block device design](block.md).*

```rust
pub struct BlockProtocol;

impl Protocol for BlockProtocol {
    type Config = BlockConfig;
    type Request = BlockRequest;
    type Reply = BlockReply;
    const ID: ProtocolId = BLOCK_PROTOCOL_ID;
}
```

## Exchangeable message types

The exchange contract places six requirements on a message type `M`. Each is expressed in Rust types, and the compiler checks most of the contract. The last column shows where a run-time check or an audit is needed as well.

| Requirement | Expressed in Rust as | Satisfied by | Checked by |
|---|---|---|---|
| **Exchangeable parts.** Every field of `M` has an exchangeable type. | A bound `F: Message` on each field type `F` | Protocol author | Compiler; build checks, which admit no other `Message` implementation |
| **Defined wire layout.** Both builds share the layout of the bytes that cross. | `M::Wire`, which the macro declares `#[repr(C)]` or `#[repr(u8)]` | Derive macro; the core crate for leaf types | Audit of the macro and the leaf implementations; the compiler does not verify that `Wire` has a C layout |
| **Self-contained and bounded.** A wire value has a fixed size, and transfer follows no pointers. | `Wire: Sized`; no `Message` for `Vec`, `String`, or `Box`; `BoundedVec<T, N>` for lists | The core crate, which implements `Message` for no heap container; the protocol author, who chooses each `N` | Compiler; `BoundedVec` at run time |
| **Ownership moves to the receiver.** The receiver needs nothing from the sender to use or drop the value. | Messages pass by value; no `Message` for references, `Box`, or function pointers; resources cross through retaining hooks | Derive macro; the core crate’s resource hooks | Compiler; the framework, which resolves each resource at run time |
| **Stable capture.** The value is valid and cannot change while it is copied. | The framework owns the moved value; no `Message` for `Cell`, atomics, or locks | vOSTD | Compiler |
| **Same definition on both sides.** The image and the host were built from one definition of `M`. | `M::DIGEST` | Operator, who builds both from one revision | Discovery, which compares digests |

The payload bytes that a `KletBuf` gives access to are not part of a message; [separate rules](kernelet-buffers.md#synchronization-and-host-access) govern them.

<div class="background">

**Rust: copying.** `Copy` permits duplicating a value within Rust's ownership rules; shared references and raw pointers can also be `Copy`. Being `Copy` does not keep referenced storage alive after its owner releases it. See the [Copy contract](https://doc.rust-lang.org/std/marker/trait.Copy.html).

</div>

Two familiar Rust properties play no part in these requirements. `Copy` is neither sufficient nor necessary: a shared reference is `Copy` yet borrows the sender’s memory, while a request that carries a `KletBuf` is exchangeable without being `Copy`. Nor must a protocol author write `#[repr(C)]`: the C layout belongs to the generated wire form, not to the type that the frontend uses. A type that already has a C layout and holds only plain fields serves as its own wire form. The admission examples after the next table show these cases.

The framework initially supports these types and compositions:

| Type | Admission rule |
|---|---|
| Scalars | `()`, integers, floats, `bool`, and `char`. The type digest covers architecture-dependent sizes and alignments, such as those of `usize` and `u128`. |
| Structs, newtypes, and enums | Every field is exchangeable. The type derives `Message`, and the macro rejects a type that implements `Drop`. A type need not implement `Copy`. |
| Tuples and arrays | Every element is exchangeable. The framework implements `Message` for them, with a C-layout wire form. |
| `Option<T>` and `Result<T, E>` | Their contained types are exchangeable. Rust specifies no layout for these enums in general, so the framework implements `Message` for them with a C-layout wire enum. Conversion preserves the active variant. |
| Framework `BoundedVec<T, N>` | Elements are exchangeable and the const parameter `N` fixes the maximum length. The wire form is a length followed by `N` inline element slots, of which only the live elements are initialized and read; no allocation pointer crosses. Ordinary `Vec`, `String`, `Box`, and `Arc<T>` have no implementation. |
| Thin raw pointers, `*const T` and `*mut T` for sized `T` | Transfer only the opaque address. The pointee is neither traversed nor retained and need not be exchangeable. No host access authority follows from the address. |
| Kernelet buffers: `KletBuf<Readable>`, `KletBuf<Writable>` | Audited hooks move the right to access a byte range of DMA storage from a kernelet to the host, and retain that storage until the backend returns the buffer. The buffer crosses as a C-layout descriptor of its range. It is neither `Copy` nor `Clone`, and it travels only in requests: the initial hooks carry no buffer to another kernelet or in a reply. OSTD’s DMA objects themselves, `DmaCoherent` and `DmaStream`, are not exchangeable; see [Kernelet buffers](kernelet-buffers.md). |
| Pipe endpoints: `Producer`, `Consumer` | Audited hooks move the producer or consumer role and retain its pipe storage. These types are neither `Copy` nor `Clone`. An endpoint cannot be sent during a reservation: the borrow checker prevents the move while the reservation is live, and the framework rejects the transfer if a forgotten reservation is still recorded. `ProducerReservation<'_>` and `ConsumerReservation<'_>` are local borrows and are not exchangeable. |

References, function pointers, trait objects, unions, `MaybeUninit`, and interior-mutable types have no implementation in this version. References and safe function pointers would let safe receiver code access data or execute code whose lifetime has not been established. Other unsupported types require a separate audited extension; wrapping them in a `Copy` or `#[repr(C)]` struct does not make them admissible.

Raw pointers are permitted as data because safe code cannot dereference them. Transfer preserves their addresses without promising that they remain valid for memory access, even if echoed back to the sender. Trusted host adapters obtain buffer access through retained DMA resources, never by trusting a raw-pointer field. This distinction follows Rust's separation between [carrying a pointer and using it to access memory](https://doc.rust-lang.org/std/ptr/index.html#safety).

*Proposed admission examples; `Message` is the trusted derive macro.*

```rust
#[repr(C)]
#[derive(Clone, Copy, Message)]
struct ReadRange { sector: u64, bytes: u64 } // Exchangeable; it is its own wire form.

#[derive(Message)]
struct ReadRequest {
    range: ReadRange,
    destination: KletBuf<Writable>, // Exchangeable; crosses as a descriptor of its range.
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Borrowed<'a> { bytes: &'a [u8] } // Cannot derive Message.
```

## Transfer representation

Shared Rust types define the structure of a message, and their wire forms define what crosses between the two separately built sides. A request crosses in three steps:

1. **To the wire form.** vOSTD converts the submitted value to `M::Wire`. A plain field is copied. A resource field goes through its audited hook, which retains the backing storage and writes a C-layout **descriptor** in the field’s place. For a buffer, the descriptor gives the address of the range in the kernelet’s memory, the permitted access, and the number of the [buffer slot](kernelet-buffers.md#buffer-slots) that retains the storage. A frontend’s `KletBuf` holds an `Arc` of its DMA object, but that `Arc` stays in the kernelet, in vOSTD’s record of the buffer; no `Arc` pointer or reference count appears in the wire form.
2. **Across the boundary.** One copy moves the wire value into host-owned storage through the service ABI. The copy is bounded by `size_of::<M::Wire>()`.
3. **Back to the Rust form.** The host framework converts the wire value to a value of `M` as the host build compiled it. A plain field is copied. For a resource field, the hook checks the descriptor against the host’s own records and builds the host side of the resource, such as a `KletBuf` that owns a lease on the storage.

A reply or a configuration takes the same steps in the opposite direction.

The derive macro generates the conversions in steps 1 and 3. They assign the fields of one Rust type to another, so they are ordinary safe Rust; only the resource hooks and the copy in step 2 are trusted `unsafe` code, which vOSTD and the host framework supply. Generated field bounds and compile-time assertions check nested types and concrete generic instantiations; the macro does not guess their properties from names. The macro and its support code still belong to the TCB, because the wire definitions and the digests come from them. Only the framework can invoke a conversion or a resource hook, so safe code cannot turn a descriptor of its own making into a `KletBuf`.

Conversion is not serialization. The wire form is a Rust type in a fixed layout, so the compiler turns the field assignments into plain copies. A type that already has a C layout and holds only plain fields is its own wire form, and steps 1 and 3 do nothing for it; `ReadRange` above is an example. Resource fields still cost CPU time: the design eliminates encoding work, not ownership accounting or metadata capture.

The kernelet–host boundary uses a small versioned service ABI carrying scalars and wire values. **Metadata**, the operation description and resource identifiers, is captured into host-owned storage before asynchronous dispatch; **payload**, the actual I/O bytes, stays in retained storage. A wire value contains no sender-local owning objects. It can contain padding bytes, which safe code on either side cannot read and trusted code never interprets. Raw-pointer fields travel as addresses. The framework carries a wire value to the worker that runs the handler and converts it there.

Build and loader checks must admit only trusted generated or audited implementations, including their transitive dependencies and macro expansions; a top-level `unsafe` lint alone does not establish the transfer invariants. Protocol definitions remain above vOSTD, so adding an operation requires no handwritten device-specific unsafe code.

Submission captures a valid typed value while it remains stable, preserving `bool`, `char`, and enum validity. Byte-oriented ingress must instead validate before constructing Rust values. Runtime checks still enforce sizes, device state, rights, and retention. Capture is synchronous and bounded; the host retains no caller argument address afterward.
