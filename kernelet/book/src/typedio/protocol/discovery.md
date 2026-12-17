# Discovery and Configuration

Before a frontend can submit I/O, it must find a device, verify that it
understands its protocol, and open a queue.
This document describes how frontends discover devices, inspect
configurations, and establish the submission channel.

Three principles govern discovery and opening:

- **Discovery requires schema agreement.** The host will not hand the frontend
  a `Device<P>` whose configuration, request, or reply types have schemas that
  do not match the frontend's compiled definitions.
- **Device handles are capabilities.** Possessing a `Device<P>` handle grants
  access to a specific attachment. A resource identifier alone (port number,
  device name) is never sufficient.
- **Opening reserves credits.** A queue pre-reserves one completion slot per
  accepted request, so a full reply queue cannot block cleanup of an earlier
  request.

---

## Device attachments

Devices do not appear spontaneously.
The **holder** — the host process that creates and controls a kernelet —
attaches devices before the kernelet starts.
Each attachment specifies:

- A protocol identifier and version.
- The device instance (which disk, which vsock CID, which network interface).
- Resource limits: maximum queue depth, maximum DMA bytes in flight,
  per-operation transfer limits.
- Access restrictions: for block, which sector range; for vsock, which peer
  CIDs and ports are permitted.

The holder may attach several devices of the same protocol type.
A kernelet with two block attachments might have one for a root filesystem
and one for a data volume, each with its own capacity and access restrictions.

A frontend cannot bypass these restrictions:
the host validates every submitted operation against the attachment,
regardless of what the frontend requests.

---

## Discovery

`discover::<P>()` returns every attachment whose protocol matches `P`
and whose schemas match the frontend's compiled types:

```rust
/// Returns matching attachments after validating their schema and generation.
/// Unsupported schemas return an error rather than an unchecked typed device.
pub fn discover<P: Protocol>() -> Result<Vec<Device<P>>, DiscoverError>;
```

The discovery checks are:

1. **Protocol identity.** The attachment was registered with the same
   `Protocol::ID` as `P`.
2. **Schema agreement.** The attachment's digests for `P::Config`,
   `P::Request`, and `P::Reply` match the frontend's compiled digests
   exactly — same fields, same types, same variants, same limits.
3. **Generation validity.** The attachment has not been removed and
   replaced; its generation counter matches the current holder assignment.

If schemas do not match, the attachment is not returned —
the frontend never receives a `Device<P>` handle whose types
it cannot safely interpret.

An empty result means no matching attachment is configured —
the frontend handles this as a missing device, not a protocol error.

---

## The `Device` handle

A `Device<P>` is a capability.
It carries a validated configuration snapshot and the authority to open
queues against that attachment.

```rust
/// An attachment authorized for the current kernelet.
pub struct Device<P: Protocol> {
    // Private fields: capability, validated schema, generation.
}

impl<P: Protocol> Device<P> {
    /// Returns the validated configuration snapshot for this attachment
    /// generation.
    pub fn config(&self) -> &P::Config;

    /// Opens a bounded queue with negotiated features and completion credits.
    /// May allocate and sleep; must not run under a spin-lock or
    /// interrupt-disable guard.
    pub fn open(&self, options: QueueOptions) -> Result<Queue<P>, OpenError>;
}
```

`config()` returns a reference to `P::Config`, the protocol-defined
configuration type that was validated during discovery.
For a block device, `BlockConfig` supplies capacity, logical-block size,
transfer limits, and read-only status.
For a vsock device, `VsockConfig` supplies the attachment's assigned CID
and limits on flows, pipe capacity, and control-queue depth.

Because the schema was validated during discovery, the frontend can rely on
the configuration's fields without re-checking the schema —
but it must still respect the runtime limits (block size, sector range).

---

## Reconfiguration and generations

The holder may remove an attachment and replace it with a new one while
the kernelet is running.
Each attachment has a **generation counter**.
A `Device<P>` handle is bound to the generation active at discovery time.

When the holder removes an attachment:

1. New submissions against that generation are rejected.
2. The attachment's IRQ lines signal `REMOVED`.
3. Accepted requests finish normally — removal does not cancel active I/O.
4. After all accesses end, the old generation's resources are retired.

The holder may then attach a new device with the same protocol.
Its generation counter is incremented.
Handles from the old generation cannot name the new attachment —
the host validates the generation on every submission.

A frontend observing the `REMOVED` event drains its remaining completions,
unbinds its IRQ line, and calls `discover::<P>()` again to obtain fresh handles
if the holder reattached the device.

Generation counters never wrap: if a counter space is exhausted,
that attachment slot is permanently disabled rather than risk reuse.

---

## Opening a queue

`Device::open(options)` creates a `Queue<P>` — the submission and completion
channel for a specific device attachment.
The returned queue is bound to the attachment's protocol and generation;
neither changes over the queue's lifetime.

Opening reserves **completion credits**:
one reply slot for each request the queue can accept.
A credit is reserved before `try_submit` accepts a request,
so a full reply queue cannot block cleanup —
every accepted request already owns the slot its completion will occupy.

`open()` may allocate and may sleep.
It must not be called under a spin-lock or interrupt-disable guard.
Drivers call it during initialization, outside the submission path.

`QueueOptions` negotiates features between the frontend and the attachment:
maximum queue depth, supported operations (flush, discard, write-zeroes),
and protocol-specific settings.
The host may grant fewer credits than requested, or reject unsupported
negotiation options.

If opening fails — the attachment was removed between discovery and opening,
or the requested options are unsupported —
the `Device<P>` handle remains valid for another `open()` attempt with
different options.

---

## What does not belong here

This document covers finding devices and opening queues.
The following topics are in other sections:

- Submission and completion through an open queue: [Request pipeline](../request-pipeline/README.md).
- How DMA buffers are prepared and retained: [DMA and resources](../dma-and-resources/README.md).
- How the host framework retains buffers and retires them after completion:
  [DMA and resources](../dma-and-resources/README.md).
- Exact signatures and error variants for `discover`, `config`, and `open`:
  [Interface specifications](../interface-spec/README.md).

---

## What's next

[Request pipeline](../request-pipeline/README.md) follows a request from `try_submit`
through host admission, backend dispatch, completion publication, and
IRQ-driven draining — the stages that begin where discovery ends.