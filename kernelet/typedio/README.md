# TypedIO

TypedIO connects safe device protocols and host backends through one endovisor service. This workspace contains `core` (`typed_io`), the `derive` proc macro, `protocols`, safe `backends`, and the `hostlib` static library. It is independent of the image workspace so host tests and the module's `build-std` configuration do not change native Asterinas dependencies. The repository's `rust-toolchain.toml` selects the compiler.

From the repository root, run these offline, native tests:

```sh
cargo test --manifest-path kernelet/typedio/Cargo.toml --offline -p typed_io -p typed_io_derive --no-default-features
cargo test --manifest-path kernelet/typedio/Cargo.toml --offline -p typed_io --features host
cargo check --manifest-path kernelet/typedio/Cargo.toml --offline -p typed_io_protocols --features image
```

Equivalently, inside this directory, `cargo test --offline -p typed_io --no-default-features` tests the common part and derive integration. The host tests use mock C shims and test admission rollback, request credits, faulted output copies, cancellation, IRQ rearm, return records, closed queues and page survival across detach. They do not exercise Linux locking, memory accounting or module loading.

Build the module and existing Asterinas image with:

```sh
VDSO_LIBRARY_DIR=/root/linux_vdso LINUX_MIRROR=file:///opt/kernelet/linux make -C kernelet stage-asterinas
```

`endovisor-module` also builds the host archive offline for `x86_64-unknown-none`, using `-Zbuild-std=core,alloc,compiler_builtins` without `compiler-builtins-mem`, static relocation, kernel code model, no red zone, aborting panics and PLT calls. The relocatable object localizes defined symbols other than `tio_*`; undefined kernel/shim symbols remain global. Kbuild copies `typedio_rust.o_prebuilt` explicitly. Cargo tracks all Rust dependencies on each Make invocation. The kernel needs no Rust configuration.

For workload launches, `ASTER_RAMDISK_MIB=64` attaches a writable volatile RAM disk. `ASTER_BLOCK=/dev/vda` and `ASTER_VSOCK_CID=3` reach explicit `EOPNOTSUPP` stubs. `QEMU_EXTRA` can supply additional outer Linux drives. No device is attached by default. `sandbox_attach_device` and `sandbox_attach_ramdisk` are available to other holders.

## Shared ABI

`core/src/abi.rs` is authoritative. All pointers are instance addresses; the host checks that each bounded copy lies in grant data, an appropriate image segment, or a retained guest stack, then uses a fault-safe copy. Services return a nonnegative result or negative Linux errno. Unused arguments and reserved fields must be zero.

| Op | Number | a0, a1, a2, a3 | Result |
|---|---:|---|---|
| DISCOVER | 0 | protocol ID, index, DeviceInfo pointer, 0 | 0 or ENOENT |
| GET_CONFIG | 1 | attachment, bytes pointer, exact length, 0 | 0 |
| OPEN_QUEUE | 2 | attachment, QueueOptions pointer, 0, 0 | positive queue ID |
| CLOSE_QUEUE | 3 | queue, 0, 0, 0 | 0; queue remains drainable |
| SUBMIT | 4 | queue, wire pointer, exact length, tag | positive request sequence |
| POP | 5 | queue, PopOut pointer, mode (0 full / 1 prefix), 0 | 0 or 1 completion; either can return buffers |
| CANCEL | 6 | queue, request sequence, 0, 0 | 0 or ENOENT; separately POP returns |
| BIND_IRQ | 7 | queue, line 0..255 or u64::MAX to unbind, 0, 0 | 0, delivery suppressed |
| TAKE_EVENTS | 8 | queue, 0, 0, 0 | latched bits, atomically cleared |
| REARM | 9 | queue, mode (0 check / 1 acknowledge causes), 0, 0 | 1 armed, 0 requires another drain |
| PIPE_RESERVE/COMMIT/SET_INTEREST/CLOSE | 10..13 | reserved | EOPNOTSUPP |
| RETIRE_QUEUE | 14 | closed queue, 0, 0, 0 | 0, or EBUSY until all records/leases drain |

IDs are never reused within an instance; request sequences are never reused within a queue. Tags must be unique among accepted requests and unread completions. CLOSE rejects further submissions, marks unfinished requests cancelled, and retains queues for late returns. After draining, RETIRE releases the registry reference. The image's closed-queue IRQ list must keep polling/acknowledging until RETIRE succeeds. Polling/unbound queues need not use REARM. BIND and REARM record the submitting vCPU; notifications fall back to another live carrier. After unbinding, a previously latched line bit may still cause a harmless empty callback; synchronize image callbacks/workers before reusing their state.

Queue REARM mode 1 consumes latched causes and checks completion/return records under the publication lock. The frontend must retry blocked submissions even when rearming succeeds, since capacity causes were acknowledged. Endpoint REARM still accepts only mode 0.

The C-layout control records use native little-endian integers:

* `Digests { config:u64, request:u64, reply:u64 }`, 24 bytes.
* `DeviceInfo { attachment:u32, abi_version:u32, digests:Digests, config_len:u32, reserved:u32 }`, 40 bytes; TypedIO ABI version 1.
* `QueueOptions { depth:u32, buffer_slots:u32, max_buffer_pages:u32, reserved:u32, digests:Digests }`, 40 bytes. Limits: depth 1..256, slots 0..1024, pages per buffer 1..256; at most 64 queues and 16 attachments per instance. RAM disks permit one queue each.
* `BufferDescriptor { paddr:u64, len:u64, slot:u32, access:u32 }`, 24 bytes. `paddr` is an absolute address in the sandbox grant (not a Linux physical address). Access 1 means host-readable, 2 host-writable. Empty buffers, metadata pages, overflow, unbacked pages, excessive page spans, and duplicate/occupied slots are rejected.
* `EndpointDescriptor { id:u64 }`, reserved for pipes.
* `PopOut { request:u64, tag:u64, error:u32, reply_len:u32, return_count:u32, more_returns:u32, returns:[u32;16], reply:[u8;4096] }`, 4192 bytes. `more_returns` is 0/1. Full mode zeros unused bytes; prefix mode copies the 96-byte header and `reply_len` bytes, leaving the reply tail untouched. Both modes require full-size output storage. Ignore the entire output on EFAULT; no records are consumed on a failed copy. Successful copies acknowledge returned slots before they can be reused. Drain while `more_returns` even when POP returns zero.
* Shared IRQ record: four `AtomicU64` pending words at offset zero in a 64-byte-aligned record. Bit n means line n; image dispatch swaps the words to zero with acquire ordering. Host publication and rearm share the queue's IRQ-safe lock.

Event bits are COMPLETION_AVAILABLE=1, CAPACITY_AVAILABLE=2, BUFFER_RETURNED=4. A successful completion has `error=0`; framework errors are Cancelled=1, BackendDropped=2, Transfer=3, with zero reply length. Errnos: ENOENT=2, EIO=5, EAGAIN=11, ENOMEM=12, EFAULT=14, EBUSY=16, ENODEV=19, EINVAL=22, ENOSPC=28, EOVERFLOW=75, EOPNOTSUPP=95, ESHUTDOWN=108. EAGAIN denotes transient queue/gate/slot capacity, EINVAL permanent malformed input or digest mismatch, ENOSPC queue/attachment quotas, ENOMEM setup allocation failure. Unknown operations return EINVAL after queue lookup.

### Message representation

Message wires have alignment one, no padding and only all-bit-pattern-valid fields. Fixed-width integers use little-endian byte arrays; bool is one byte validated as 0/1; unit is empty. Arrays concatenate element wires. Option is a byte flag then its payload. BoundedVec is a four-byte little-endian length followed by N element wires; only the live prefix is decoded, the unused encoded suffix is zero. It stores elements inline and never allocates during decode.

The derive emits public `TypeWire` records: `tag:[u8;4]` followed by each field's wire. Every struct has tag zero. Enums use declaration-order tags, starting at zero, followed by all variants' fields in declaration order (union-free); inactive fields are zero and ignored on decode. Fields are named `v<variant-index>_f<field-index>`. Integer widths, container bounds, names, shape, order, child digests and wire size/alignment enter const FNV-1a digests. Names are length-prefixed to avoid ambiguous concatenations. Protocols assert each wire is at most 4096 bytes. Digest equality checks compatibility, not authenticity.

Block protocol ID is `0x00424c4f434b`. `BlockConfig` contains capacity_sectors, logical_block_size, max_segments, max_request_bytes, read_only, flush_supported (wire size 26). `Sector(u64)` has wire size 12. BlockRequest tags Read=0, Write=1, Flush=2; read/write each contain Sector and BoundedVec of 32 appropriately typed buffer descriptors (wire size 1572). BlockReply contains BlockStatus (wire size 8). Status tags are Success=0, IoError=1, OutOfRange=2, Invalid=3, ReadOnly=4, Unsupported=5. Sectors/logical blocks are 512 bytes; RamDisk allows 32 segments and 1 MiB per request. Flush orders completed volatile memory copies and does not promise power-loss durability.

## Lifetime and locking

Queue opening reserves request records, completion/return capacity, host slots and each slot's page-pointer array. Admission has an atomic gate: only one handler per queue runs at once; contenders receive EAGAIN and a capacity notification when the gate clears. No Linux lock is held over a backend callback. Decode snapshots metadata, pins pages into provisional slots, and commits them together before dispatch. Partial decode failure drops provisional leases without producing return records. The image then rolls back its reservations. Accepted leases each retain one queue reference; a KletBuf is one pointer. Leases access only retained Linux pages through opaque copies, never grant addresses or Rust slices of shared storage.

Drop unpins, marks the slot Returned, and appends its index to the preallocated return ring. A returned slot stays unavailable until successful POP acknowledgement; otherwise an untrusted sender could overflow the return ring by repeatedly reusing it. Request credits stay occupied until successful completion POP. Both rings are therefore bounded without allocating in publication paths. Backend drop/finish publishes exactly one completion. Backend destructors must not sleep; asynchronous adapters needing sleeping cleanup must reserve their own deferred cleanup record before submission.

Lock order is queue state -> instance routing -> C grant lock (pins), or C TypedIO IRQ routing lock (notifications). Instance registry locks are released before queue lookup results are used; configuration and discovery copies can take routing under the registry lock. Detach clears routing first, releases that lock, removes registry references, closes queues, and invokes each attachment's detached hook without framework locks. This breaks queue/instance cycles without waiting for leases. C detach runs after carriers stop and before stack/grant teardown, serialized with attachment ioctls by the sandbox mutex.

The new grant lock protects lookup-plus-get_page against reclaim's pointer clear and final grant reference release. Reclaim can seal a page concurrently: either pin rejects it, or a pin obtained before final release retains it. Teardown starts only after routing is disabled and all carrier services stop, so it needs no lock across its sleeping unmap. A separate IRQ routing lock protects borrowed carrier pointers through `klet_virq_raise`; notification never takes the legacy instance lock in interrupt context. Stack membership uses an address tree rather than a linear scan.

Rust allocation uses charged kvmalloc storage. Every dynamic allocation retains module text until a free worker releases it; deferred frees have embedded work records and do not allocate. Module-init registry storage is exempt and freed at module exit. A dedicated workqueue is destroyed at module exit, synchronizing with a worker that just dropped the last module reference. `defer` is a fallible, process-context workqueue API with its own module hold. Attach-time RAM disk allocation explicitly switches to the sandbox's memcg. Service-time allocation also installs the sandbox's retained memcg even if a carrier moved. Deferred closures retain and restore the active memcg across worker execution.

## Integration boundaries and remaining work

The image module is a compiling placeholder; resource conversions return Unsupported. The image engineer must implement frame retention, rollback, queues and IRQ dispatch. Append `typed_io: unsafe extern "C" fn(u64,u64,u64,u64,u64)->i64` to vOSTD Services after mem_reclaim, and `typedio_irq_lines: u64` to BootArgs after pte_pfn_mask. C has both fields. Shared KLET_VERSION is now 1; vOSTD already generates its constant from the UAPI header, so rebuilt existing images accept this version without a source edit. Old structure prefixes remain valid for images that do not use TypedIO. Implement VIRQ_LINES handling by swapping the shared words and dispatching IrqLine callbacks, including closed-queue returns.

Byte pipes, file BlockTarget, Vsock and `/dev/klet-vsock` are deliberately absent. Their op numbers, module boundaries, factory registration, detached hook, defer API and crate-private page accessor are reserved. The file adapter belongs inside trusted `core::host`, with safe policy in `backends::block`; it must audit concurrent payload access, retain leases through I/O, and arrange non-sleeping completion cleanup.

Specification refinements: messages use union-free, padding-free wires; CANCEL requires separate POP draining; RETIRE_QUEUE explicitly acknowledges closed queues; the pin shim takes a checked byte range rather than a precomputed page index; transient concurrent inline submissions return EAGAIN; IDs and resource quotas are explicit. There is no automatic forced cancellation of a backend that keeps or forgets a handle. Such records remain charged and prevent module unload. Linux scheduling/deadlock behavior, memcg reclaim stress, actual module loading and QEMU integration still require runtime testing on the coordinator's host.

The current `make -C kernelet check` book check requires the coordinator to update the verbatim `KLET_VERSION` and `KLET_ATTACH_DEVICE` excerpts in `book/src/design/the-endovisor-uapi.md`. Source and layout checks can be run independently; this task leaves the book unchanged.
