# Device discovery and configuration

A frontend discovers the devices authorized for its kernelet, reads their immutable configuration, and opens bounded request queues. A **device attachment** binds one protocol, one backend, and its effective configuration to a sandbox. A `Device<P>` is the image’s validated handle to that record.

<div class="background">

**Protection: capabilities.** A capability grants specified operations on a resource. Private constructors prevent safe image code from forging TypedIO handles. The host nevertheless resolves every received identifier against the submitting instance’s records; an ABI integer alone is not authority.

</div>

The **holder**, the host process controlling the sandbox descriptor, attaches devices with `KLET_ATTACH_DEVICE` before the first carrier starts. The caller must belong to the sandbox’s control group. The sandbox mutex serializes attachment against startup and teardown; an already started or dying sandbox returns `EBUSY`. Attachments cannot be added, removed, or replaced afterwards.

*Unchanged from `endovisor/uapi/endovisor.h` (`klet_device`, `KLET_ATTACH_DEVICE`).*

```c
struct klet_device {
	__u32 type; // `enum klet_device_type`
	__s32 fd;
	__u32 flags; // `KLET_DEVICE_*`
	__u32 value;
};
#define KLET_ATTACH_DEVICE _IOW(KLET_IOC, 0x11, struct klet_device)
```

The record is 16 bytes. `KLET_DEVICE_READONLY`, flag bit 0, restricts Block or RAM-disk writes. A successful attach returns the nonnegative attachment index; errors return negative Linux errno internally and follow ordinary ioctl error reporting to userspace.

| Type | Holder input |
|---|---|
| `KLET_DEVICE_BLOCK` (1) | Regular-file or block-device `fd`; `value = 0`; optional read-only flag |
| `KLET_DEVICE_RAMDISK` (3) | `fd = -1`; byte size in `value`; optional read-only flag |
| `KLET_DEVICE_VSOCK` (4) | `fd = -1`; context ID in `value`; zero flags |

A factory registered at module initialization validates the input, retains resources, constructs the backend, and encodes its configuration once. Failed construction exposes no attachment. A RAM disk is zeroed, nonempty, sector-aligned, and at most 1 GiB. A Vsock **context ID** (CID) addresses the kernelet in host routing: valid assigned CIDs are 3 through `u32::MAX - 1`, unique among live attachments; CID 2 identifies the host. `KLET_DEVICE_NET` is declared but unsupported.

For Block, the adapter takes its own file reference, so the holder can close its descriptor after attachment. The file must be readable and implement `read_iter`; writable attachments additionally require write permission and `write_iter`, and reject append mode. Block-device read-only state is enforced. Geometry derives from device size and alignment or, for regular files, file size and conservative filesystem-block alignment. Capacity is rounded down to that alignment. Alignments outside 512 bytes through one page are rejected.

**Current limitation.** Attachment configuration is immutable, but the backing file or device is not frozen. External truncation, shared writes, removal, and file-flag changes can affect later I/O. There is no exclusive-use policy, configuration-change notification, arbitrary sub-file extent, or holder-configurable peer restriction. The ioctl exposes neither queue quotas nor pipe-capacity tuning.

`discover<P>` enumerates matching attachments in attachment-index order. It claims no device, and repeated calls return handles to the same records. For each attachment it checks `DeviceInfo`, then fetches and decodes the exact configuration wire. A failure returns no handles from that discovery call.

`DeviceInfo` contains the attachment index, TypedIO ABI version, configuration length, three type digests, and a zero reserved field. The image checks the ABI version, the configuration length, the three digests, and the reserved field before exposing `config()`, and uses the attachment index that the host reported to fetch the configuration. Queue opening supplies the same digests for a second host check. TypedIO’s `abi::VERSION` is currently 1; the shared image/UAPI `KLET_VERSION` remains 0 during prototyping. Neither number permits arbitrary mixed revisions: rebuild the endovisor, host tools, and images together. There is no optional-feature negotiation or independent protocol-evolution policy.

*Simplified from `typedio/core/src/image/queue.rs` (`Device`, `discover`, `QueueOptions`). Method bodies and private fields are omitted.*

```rust
pub struct Device<P: Protocol> { /* private binding and config */ }
pub fn discover<P: Protocol>() -> Result<Vec<Device<P>>, DiscoverError>;
impl<P: Protocol> Device<P> {
    pub fn config(&self) -> &P::Config;
    pub fn open_queue(&self, options: QueueOptions) -> Result<Queue<P>, OpenError>;
}
pub struct QueueOptions {
    pub depth: u32,
    pub buffer_slots: u32,
    pub max_buffer_pages: u32,
}
```

`DiscoverError` and `OpenError` alias `TransportError`, which carries a positive Linux errno. Invalid options or digest mismatch produce `EINVAL`, exhausted queue limits produce `ENOSPC`, allocation failure produces `ENOMEM`, and a detached instance produces `ESHUTDOWN`. Discovery ends normally at `ENOENT`.

`depth` bounds accepted requests including unread completions; `buffer_slots` bounds independently retained buffers; `max_buffer_pages` reserves each slot’s page-pointer capacity. Limits are depth 1–256, slots 0–1024, and pages per buffer 1–256, even when slots are zero. The public defaults are 64, 256, and 256. The host permits at most 16 attachments and 64 queues per instance, further restricted by each attachment. Capacities are accepted exactly or rejected, never silently reduced.

Opening reserves image tags, buffer slots, the entries of the saved-result backlog, one reusable pop record, a cleanup IRQ line, and an entry in the image’s fixed queue registry before opening the host queue. Host opening reserves request/result records, a private capture buffer, completion and return rings, a pop-output buffer, and per-slot page arrays. A **completion credit** is the reserved result slot for one request, so completion publication does not allocate or wait for another result to be consumed. Setup failure unwinds acquired resources.

Queue opening requires task context, enabled virtual interrupts, and no spin locks. Submission has the same sleeping-service constraints even though framework admission uses reserved storage: backend preparation can allocate and Linux submission can take sleeping locks. Nonblocking queue admission does not mean atomic-context execution.

Block and RAM-disk attachments permit one queue. The closed queue remains counted until `RETIRE_QUEUE` confirms that requests, leases, completions, and returns have drained. A replacement queue therefore cannot introduce a flush ahead of the old queue’s writes. Vsock permits two control queues; the frontend separates sends from posted receives so held receive requests cannot exhaust send credits. The common queue ABI does not assign queue roles.

`BlockConfig` advertises capacity in 512-byte sectors, logical-block size, maximum segments, maximum request bytes, read-only policy, and flush support. Both backends advertise up to 32 segments and 1 MiB per request. RAM-disk flush orders volatile copies and does not provide power-loss durability. `VsockConfig` advertises CID, attempt epoch, 128 flows, 1 MiB pipes per direction, two control queues, and maximum control depth 256. The attempt epoch distinguishes connection attempts from successive attachments that reuse a CID. The current Asterinas Vsock frontend selects the first discovered attachment and opens queues of depth 32; Block registers all discovered disks.

The Asterinas launcher attaches devices before starting carriers. `ASTER_BLOCK` names the outer Linux backing path; the launcher tries `O_DIRECT` and falls back to buffered open when direct open is unsupported. `ASTER_BLOCK_RO=1` restricts disk writes, including RAM-disk writes. `ASTER_RAMDISK_MIB` selects RAM-disk size, with zero disabling it; `ASTER_VSOCK_CID` selects the CID. No device is attached by default. `ASTER_VSOCK_SPIN=0` adds `typedio_vsock_spin=0` to disable guest adaptive polling; `ASTER_HOST_VSOCK_SPIN_US` sets the host module’s polling limit from 0 through 50 microseconds, default 20. The [Vsock chapter](vsock.md#data-path-and-waiting-policy) explains that CPU/latency tradeoff.

The integration targets are `make -C kernelet typedio-block-test`, `make -C kernelet typedio-vsock-test`, and `make -C kernelet typedio-vsock-bench`. The block test writes its selected disk; its default disposable RAM disk avoids modifying a holder’s persistent storage. Tests cover one and two vCPUs and require clean sandbox teardown and module unload. [Performance results](performance-results.md) reports measurements separately from these functional checks.
