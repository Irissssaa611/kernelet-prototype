# Device discovery and configuration

A frontend must find a device it is allowed to use and learn its limits before submitting I/O. `discover<P>` returns matching `Device<P>` handles; `config` exposes an attachment's configuration, and `open_queue` creates its request queue.

<div class="background">

**Protection: capabilities.** A capability is an unforgeable handle granting specified access to a particular resource, such as permission to read a file. Possession confers that access; a resource identifier alone does not. Systems that reuse handle slots can attach an object *generation* to distinguish a removed resource from its replacement and reject stale handles.

</div>

The **holder**, the host process that creates and controls a kernelet, attaches devices when it creates the kernelet, assigning a device instance and restricting its resources, peers, and access rights.

The set of attachments is fixed when the kernelet is created: live reconfiguration is a [non-goal](README.md#design-goals-and-requirements) of the initial design. An attachment exists from the creation of the kernelet until the kernelet stops, so a device handle never goes stale, and a driver needs no notice that a device has appeared or disappeared.

`discover` is a query. It reports the attachments of the given protocol and changes no state: it claims no device and invalidates no earlier handle. Every call returns the same attachments, in the same order, as new handles. A driver normally calls it once, when it starts.

Two handles to one attachment give no more authority than one. A handle only names an attachment, and the attachment, not the handle, limits what a kernelet may do with it. In particular, the attachment bounds the number of queues that can be open at once. A block attachment allows one, so a second `open_queue` fails, whichever handle it is called on.

TypedIO’s device handles and kernelet buffers serve as capabilities. Trusted code constructs them with private fields, a device handle through discovery and a `KletBuf` from a DMA object, so safe code cannot forge one, and a `KletBuf`’s range limits the bytes that a request may access. Holding such an object is the authorization: the host makes no separate decision about whether a kernelet may use a device or a buffer that it holds.

A capability does not cross the boundary as a Rust reference, however. Its wire form carries an identifier, or for a buffer a range of the kernelet’s memory, which the host checks against its records of the submitting instance. The check serves two purposes. It rejects an identifier that no longer names a live record, such as that of a queue that the frontend has closed; possession cannot express that kind of withdrawal. It also keeps a fault in vOSTD from reaching another sandbox’s resources, as the endovisor’s [grant check](../design/tenant-memory-on-linux-page-tables.md#the-four-edits) does for page mappings.

Discovery checks the protocol identity, framework ABI version, and supported features. It also compares the type digests of the configuration, request, and reply types that the image computed with those that the host computed, and binds a device only if all three pairs are equal. The initial design requires equality because it defines no compatibility between different definitions of a message. A frontend and its backend therefore evolve together by being rebuilt from one revision, and a stale pair fails here instead of misreading memory. A later revision can relax this rule to let the two [evolve independently](where-the-backend-lives.md#what-separate-builds-cost-and-how-the-design-pays). The checked binding is retained in `Queue<P>`; submission obtains type information from `Message`, never from a caller-provided digest.

Opening allocates everything that the queue will later need. In the kernelet, vOSTD allocates the queue’s state and the kernelet halves of its [buffer slots](kernelet-buffers.md#buffer-slots). In the host, the framework allocates the queue’s record with the host halves of the slots, the storage for return records, and the **completion credits**, one reply slot for each request that the queue can accept. A credit is reserved before accepting a request so a full reply queue cannot block cleanup.

This is the one place where a queue allocates, and that is its purpose: `try_submit`, completion, and the return of a buffer use only the storage reserved here, so they never wait for memory and never fail for lack of it. `open_queue` itself gives no such assurance. Its host half allocates with Linux’s ordinary allocation, which may sleep while Linux reclaims memory, so the call can take long. This places no special rule on its caller. A carrier can lose its processor at any point, whether Linux preempts it or it blocks inside a host call, and a kernelet stays correct in either case, as [Sharing a processor politely](../design/sharing-a-processor-politely.md) explains. A driver opens its queues during initialization simply because the I/O path should not pay for allocation.

*Proposed discovery and opening APIs.*

```rust
/// An attachment authorized for the current kernelet.
pub struct Device<P: Protocol> { /* private capability and config */ }

/// Returns a handle for each attachment of protocol `P`, after validating
/// its type digests. A query without side effects: every call returns the
/// same attachments, in the same order, as new handles.
/// A digest mismatch returns an error rather than an unchecked typed device.
pub fn discover<P: Protocol>() -> Result<Vec<Device<P>>, DiscoverError>;

impl<P: Protocol> Device<P> {
    /// Returns the validated configuration of this attachment, which is
    /// fixed for the lifetime of the kernelet.
    pub fn config(&self) -> &P::Config;

    /// Opens a bounded queue with negotiated features and completion credits.
    /// Fails if the attachment allows no further queue.
    /// Allocates all storage that the queue will need, so it can take long
    /// and can fail for lack of memory; later queue operations cannot.
    pub fn open_queue(&self, options: QueueOptions) -> Result<Queue<P>, OpenError>;
}
```

The block configuration supplies capacity, logical-block size (the required transfer unit), transfer limits, and read-only policy. Selecting a device does not bypass those limits: the host checks each submitted operation against the attachment.
