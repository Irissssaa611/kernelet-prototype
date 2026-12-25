# Device discovery and configuration

A frontend discovers the attachments authorized for its kernelet, reads their immutable configuration and opens bounded request queues. A **device attachment** is the host record binding one protocol, one backend and its effective configuration to an instance. A `Device<P>` is the image’s validated handle to that record.

<div class="background">

**Protection: capabilities.** A capability is a handle granting specified operations on a resource. Private constructors prevent safe image code from forging TypedIO handles. The host still resolves every received identifier against its own instance records: an integer sent through the ABI is not itself proof of authority.

</div>

The **holder**, the host process controlling the sandbox descriptor, configures devices through `KLET_ATTACH_DEVICE` before the first carrier starts. The existing declaration is in `endovisor/uapi/endovisor.h`; `endovisor/sandbox.c` currently returns `EOPNOTSUPP`. TypedIO extends that ioctl and the userspace helper rather than obtaining device configuration from the image.

A backend factory registered at module initialization constructs the backend and `P::Config` from the holder’s parameters and the retained host resource. It validates the parameters, derives actual capabilities, applies restrictions and stores the resulting configuration wire form in the attachment. Discovery returns that stored value; it does not recompute geometry or transfer a unique resource each time.

| Attachment | Holder input and constructor responsibility |
|---|---|
| Block | An open regular-file or block-device descriptor and optional `KLET_DEVICE_READONLY`; take an independent file reference, derive capacity and transfer properties, and enforce the effective access policy. |
| RAM disk | A size in bytes; allocate zeroed backing charged to the sandbox and construct block configuration for that size. |
| Vsock | A context identifier (CID), the address of this kernelet in Vsock routing; require CID at least 3 and uniqueness among live sandboxes. CID 2 denotes the host. |

The constructor must reject invalid or unrepresentable inputs and roll back resource references, allocations and CID reservations on failure. A Vsock CID must fit the socket address representation; it cannot be silently truncated. The precise ioctl extension for RAM-disk size and CID remains to be defined while preserving the current layout where possible. The existing ioctl has only type, file descriptor, flags and padding, so the book does not imply that those new inputs already have a binary encoding. Subrange policy, additional peer restrictions and configurable attachment limits likewise need explicit UAPI fields before holders can request them.

Attachment setup and first startup must share a cutoff: after the sandbox starts, no attachment can be added, replaced or removed. The attachment identity and advertised configuration remain stable until shutdown. Host files and devices can nevertheless fail or change externally; stable identity does not guarantee successful I/O. Backends must return device errors for unavailable resources and reject unusable queue opens. The initial design supplies no live configuration-change notification or recovery policy.

`discover<P>` enumerates the immutable attachment list in attachment-index order for protocol `P`. An index identifies an attachment only within the calling instance. Discovery claims no device and invalidates no earlier handle. Repeated successful calls yield new handles to the same attachments. The vector-returning API exposes handles only after validating the whole result; an allocation, compatibility or configuration-decoding error returns no handles from that call.

The fixed discovery header contains the attachment index, ABI version, configuration length and the three type digests. The image validates that header and checks the length and digests before decoding `P::Config::Wire`. The validated binding belongs to `Device<P>` before `config()` is exposed and passes into each `Queue<P>`. Queue opening checks the binding again. The initial design has no optional-feature negotiation: matching definitions and explicit configuration limits determine supported behavior.

`KLET_VERSION` stays at `0` during prototyping. Its equality cannot establish compatibility between arbitrary builds; the endovisor, host tools and images must come from the same revision. Type digests detect definition mismatches, but not every change to generator code, resource hooks or semantics. Protocol identifiers and the discovery record’s exact field layout must be fixed in the shared ABI; the design does not define an independent version-evolution policy.

A handle authorizes only its designated resource and operations. It does not waive queue limits, resource state checks or backend validation. Buffer acceptance resolves currently backed data pages through the submitting instance’s private grant records and acquires page references. Tenant page mappings do not supply that check: vOSTD writes their leaves itself, as [Tenant memory on Linux’s page tables](../design/tenant-memory-on-linux-page-tables.md) explains.

*Proposed discovery and opening APIs. `DiscoverError` distinguishes allocation failure, incompatible definitions and malformed configuration. `OpenError` distinguishes invalid options, incompatible binding, unavailable attachment, queue-limit exhaustion and allocation failure; their exact enum spellings are not fixed here.*

```rust
pub struct Device<P: Protocol> { /* private binding and validated config */ }

pub fn discover<P: Protocol>() -> Result<Vec<Device<P>>, DiscoverError>;

impl<P: Protocol> Device<P> {
    pub fn config(&self) -> &P::Config;
    pub fn open_queue(&self, options: QueueOptions) -> Result<Queue<P>, OpenError>;
}
```

`QueueOptions` contains `depth: u32`, the maximum outstanding requests including unread completions; `buffer_slots: u32`, the number of independently retained buffers; `max_buffer_pages: u32`, the page-pointer capacity of each slot; and configuration/request/reply digests supplied by the framework. Depth must be nonzero. A buffer-carrying protocol needs nonzero slot and page limits. Host policy bounds all values and checked allocation sizes. Opening either accepts the requested capacities or reports an error; it must not silently shrink them. No universal defaults or numerical attachment maxima are specified yet.

Opening reserves image state and slot halves, and host request records, wire capture storage, completion slots, slot halves with page-pointer arrays and a return-record ring. A **completion credit** reserves one result slot before acceptance, so publishing a result never waits for another result to be consumed. Queue opening uses sleepable host allocation charged with `GFP_KERNEL_ACCOUNT`. It requires virtual interrupts enabled, following vOSTD’s sleeping-service contract; a guest preemption guard alone does not prohibit a host sleep.

Two-sided setup must unwind completely on failure. If image allocation or IRQ setup fails after host opening, the image closes the unused host queue and releases its local state. Framework admission bookkeeping, completion publication and buffer return use reserved storage; backend work can still allocate, sleep during submission or report I/O failure. `try_submit` is therefore not an atomic-context API merely because its framework records are preallocated.

A block attachment permits one queue. Closing its last frontend handle stops new acceptance, cancels outstanding requests when their backend owners finish and discards unread results safely. Occupied image slots survive on the closed-queue cleanup list. The attachment cannot open a replacement queue until the old queue and outstanding block work are quiescent, so a new flush cannot bypass old writes. Closing and cleanup are detailed in [Request submission and completion](requests-and-completions.md).

`BlockConfig` exposes capacity in 512-byte sectors, logical-block size in bytes, maximum segments, maximum request bytes and read-only policy. These are distinct limits: sector numbering does not remove logical-block alignment requirements. The block protocol has a compile-time maximum of 32 segments; effective limits may be smaller. Vsock configuration exposes its constructor-assigned identity and effective connection/pipe limits. The [Block declarations](block.md) and [Vsock declarations](vsock.md#protocol-types-and-addressing) give the proposed fields and frontend rules. Flush capabilities, complete target-alignment restrictions, default limits and cross-peer pipe-capacity policy still need explicit definitions before these become complete implementation interfaces.
