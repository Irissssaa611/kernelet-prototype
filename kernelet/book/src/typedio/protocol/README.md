# Protocol

The frontend and backend must agree on what operations a device supports,
what each operation means, and how resources attached to a request are
transferred and retained.
The protocol layer defines the Rust types and rules that make this agreement
checkable at compile time rather than by reading a specification document.

## What the protocol layer solves

In VirtIO, the frontend and backend agree on operations by reading the VirtIO
specification and independently implementing the same binary descriptor layout.
A block read is three descriptors with specific addresses, lengths, and flags;
correctness depends on both sides interpreting the spec identically.

TypedIO replaces this with **shared Rust definitions**.
Both sides compile the same `Protocol` implementation, the same `Request` and
`Reply` types, and the same `#[derive(Message)]` annotations.
The compiler checks that the two sides agree on every field name, every type,
every enum variant — because they are the same source file.

Three questions define the protocol layer's scope:

1. **What types can cross the boundary?**
   Not every Rust type is safe to transfer between a kernelet and the host.
   The `Message` trait marks types whose values can be captured, transmitted,
   and received without depending on sender-local allocations, references,
   or destructors.

2. **How are values transferred?**
   Transfer is not serialization: a `Copy` type with a verified layout can be
   copied directly, while types carrying DMA buffers or pipe endpoints go through
   trusted hooks that retain resources and construct host-local access handles.

3. **How does a frontend discover devices and open queues?**
   Discovery returns typed `Device<P>` handles whose schemas have been validated
   against the host attachment.
   Opening a queue reserves completion credits — one reply slot per accepted
   request — so a full reply queue cannot block cleanup.

## Key concepts

**`Message` trait.**
An unsafe trait that marks a type as exchangeable across the kernelet–host
boundary.
A trusted derive macro checks that every field is recursively admissible,
generates transfer code, and produces a schema digest that identifies the type's
structure and size limits.
Primitives, bounded containers, DMA resources, and pipe endpoints have audited
implementations; references, trait objects, and `Vec<T>` have no implementation
in this version.

**`Protocol` trait.**
Groups a device's configuration, request, and reply types under a protocol
identifier:
```rust
pub trait Protocol {
    type Config: Message;
    type Request: Message;
    type Reply: Message;
    const ID: ProtocolId;
}
```
A protocol definition is safe Rust.
Adding a new device protocol requires no new unsafe code —
the `Message` derive macro and the common transfer support handle cross-boundary
transport for every protocol.

**Schema agreement.**
A schema digest is a hash of a type's structure: its fields, variants, concrete
type arguments, size limits, and layout properties.
Before accepting any request, the host checks that the frontend's schema for a
protocol matches the backend's.
Schema agreement is a necessary condition for safe transfer, not a security
guarantee — the framework still validates every resource handle at runtime.

**Admission rules.**
A type is exchangeable when:
- Every field belongs to the supported set (scalars, structs, enums, `Option`,
  `BoundedVec`, DMA resources, pipe endpoints, raw pointers as opaque addresses).
- Transfer is bounded — no following arbitrary object graphs, no unbounded
  allocation.
- The receiver owns its local value independently — no sender-local references,
  allocators, callbacks, or destructors are needed.
- Submission captures a valid typed value while its storage is stable.

**Capability-based discovery.**
The host *holder* (the process that creates a kernelet) attaches devices before
start, assigning an instance and restricting its resources and peers.
`discover::<P>()` returns `Device<P>` handles whose schemas match the protocol.
A handle is a capability: possessing it grants access to that device attachment.
Opening a `Queue<P>` reserves completion credits and binds the protocol and
attachment generation to that queue — stale handles from a removed attachment
cannot name its replacement.

## Document map

| You want to… | Read |
|---|---|
| See which Rust types can implement `Message` and why some cannot | [Exchangeable types](exchangeable-types.md) |
| Understand how values are captured, transferred, and validated | [Transfer and representation](transfer.md) |
| Learn how frontends discover devices, inspect configs, and open queues | [Discovery and configuration](discovery.md) |

The [interface specification](../interface-spec/README.md) gives the exact signatures
and contracts for every type, trait, and function described here.