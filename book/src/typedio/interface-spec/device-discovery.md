# Device Discovery

## `discover`

```rust
/// Returns every attachment whose protocol matches `P` and whose schemas
/// match the frontend's compiled types.
///
/// An attachment whose schemas do not match is omitted silently —
/// only matching attachments are returned.
/// An empty result means no matching attachment is configured.
///
/// # Context
/// Sleepable.  May allocate.  Must not run under a spin-lock or with
/// interrupts disabled.
pub fn discover<P: Protocol>() -> Result<Vec<Device<P>>, DiscoverError>;
```

**Input.** The protocol type `P` selects the device protocol.
The caller supplies no additional arguments.

**Output.**
- `Ok(devices)`: each `Device<P>` represents a matching attachment.
  The list may be empty.
- `Err(DiscoverError)`: the discovery mechanism itself failed
  (see below), not "no devices found."

**Checks performed.**
1. `Protocol::ID` matches the attachment's registered protocol.
2. Schema digests for `P::Config`, `P::Request`, and `P::Reply` match
   the attachment's digests exactly.
3. The attachment's generation is valid (not removed and replaced).

**Relationships.**
- Uses `Message::SCHEMA` from each associated type of `P`.
- Returns `Device<P>` handles that can be used with `config` and `open_queue`.

---

## `DiscoverError`

```rust
pub enum DiscoverError {
    /// The discovery service is not available (e.g., called before
    /// the kernelet's device attachments are initialized).
    Unavailable,
}
```

**Relationships.**
- Returned by `discover`.  Distinct from `OpenError`.

---

## `Device<P>`

```rust
/// An attachment authorized for the current kernelet.
/// Carries a validated configuration snapshot and the authority to
/// open queues against that attachment.
///
/// A `Device<P>` is a capability: possessing it grants access to the
/// attachment.  A resource identifier alone is never sufficient.
pub struct Device<P: Protocol> { /* private */ }

impl<P: Protocol> Device<P> {
    /// Returns the validated configuration snapshot for this attachment
    /// generation.
    pub fn config(&self) -> &P::Config;

    /// Opens a bounded request queue on this device attachment.
    ///
    /// Reserves completion credits — one reply slot for each request
    /// the queue can accept — so a full reply queue cannot block
    /// cleanup of an earlier request.
    ///
    /// The returned `Queue<P>` is bound to this attachment's protocol
    /// and generation for its entire lifetime.
    ///
    /// # Context
    /// Sleepable.  May allocate and may sleep.  Must not run under a
    /// spin-lock or with interrupts disabled.  Call during driver
    /// initialization, outside the submission path.
    pub fn open_queue(
        &self,
        options: QueueOptions,
    ) -> Result<Queue<P>, OpenError>;
}
```

---

## `Device::config`

```rust
pub fn config(&self) -> &P::Config;
```

**What it does.**
Returns a reference to the attachment's validated configuration.

**Output.**
`&P::Config` — the protocol-defined configuration type.
For block: `BlockConfig` (capacity, block size, transfer limits, read-only).
For vsock: `VsockConfig` (CID, flow limits, pipe capacity, control-queue depth).

**Relationships.**
- The config was validated during `discover` — the frontend can rely on
  its fields without re-checking the schema.
- Runtime limits (block size, sector range) must still be respected.

---

## `Device::open_queue`

```rust
pub fn open_queue(&self, options: QueueOptions) -> Result<Queue<P>, OpenError>;
```

**What it does.**
Opens a bounded request queue on this device attachment.

**Input.**
- `options: QueueOptions` — requested queue depth, supported operations
  (flush, discard, write-zeroes), protocol-specific settings.
  The host may grant fewer credits than requested.

**Output.**
- `Ok(queue)`: `Queue<P>` bound to this attachment's protocol and generation.
  Completion credits have been reserved.
- `Err(OpenError)`: the queue could not be opened.

**Error conditions.**
- The attachment was removed between `discover` and `open_queue`
  (generation mismatch).
- The requested options are unsupported.
- Insufficient host resources to reserve the requested credits.

**Relationships.**
- Returns a `Queue<P>` used with `try_submit` and `try_pop_completion`.
- The `Device<P>` remains valid for another `open_queue` attempt if this
  one fails.

---

## `QueueOptions`

```rust
pub struct QueueOptions {
    /// Requested maximum number of in-flight requests.
    /// The host may grant fewer.
    pub depth: u32,

    /// Operations the frontend intends to use.
    /// The host may reject unsupported operations during open.
    pub features: QueueFeatures,
}
```

**Relationships.**
- Passed to `Device::open_queue`.
- Actual granted depth and features are reflected in the returned `Queue`.

---

## `QueueFeatures`

```rust
bitflags::bitflags! {
    pub struct QueueFeatures: u32 {
        /// The frontend may submit `BlockRequest::Flush`.
        const FLUSH = 1 << 0;
        /// The frontend may submit discard/trim operations.
        const DISCARD = 1 << 1;
        /// The frontend may submit write-zeroes operations.
        const WRITE_ZEROES = 1 << 2;
    }
}
```

**Relationships.**
- Negotiated during `open_queue`.  The host rejects unsupported features.

---

## `OpenError`

```rust
pub enum OpenError {
    /// The attachment was removed between discovery and opening.
    Removed,
    /// One or more requested features are not supported by this attachment.
    UnsupportedFeatures,
    /// Insufficient host resources to reserve the requested credits.
    NoResources,
}
```

**Relationships.**
- Returned by `Device::open_queue`.  Distinct from `DiscoverError` and
  `SubmitError`.