# Implementation status

TypedIO’s common framework, memory-backed disk, Linux file-backed Block adapter, byte pipes, and Vsock are implemented. Asterinas kernelet builds expose `/dev/vda` and `AF_VSOCK` streams through these devices. Host applications use `/dev/klet-vsock`. Integration tests exercise both devices, and [Performance results](performance-results.md) records their measurements separately from the remaining validation work.

The endovisor, host tools, and image must be rebuilt from the same revision. `KLET_VERSION` remains `0` during prototyping. TypedIO’s discovery ABI version and protocol digests detect selected mismatches; they do not permit independent evolution of service tables, resource hooks, or semantics.

## Foundation and the memory-backed disk

The standalone workspace under `typedio/` contains five crates. `core` provides `typed_io`, with mutually exclusive `image` and `host` features for real builds. `derive` generates checked message transfer code; `protocols` defines shared Block and Vsock messages; `backends` implements safe device policy; `hostlib` links the host framework and backends into the endovisor. Protocol and backend crates forbid unsafe code. The trusted core halves, `typed_io_hostlib`, derive implementation, vOSTD, and C adapters establish the cross-boundary contracts.

The host library builds offline for `x86_64-unknown-none` with static relocation, kernel code model, no red zone, aborting panics, and PLT calls. The build combines its archive into a relocatable object, localizes defined symbols other than `tio_` entry points, and copies that object through an explicit Kbuild rule. Linux Rust support is not required. The allocator uses charged Linux storage with embedded deferred-free records; host Rust panics enter Linux’s panic path.

One appended service, `typed_io(op, a0, a1, a2, a3)`, enters the Rust dispatcher through the carrier’s Linux stack. `typedio/core/src/abi.rs` is authoritative for all operations, fixed records, identities, and limits. The implemented interface includes queue retirement, pipe readiness and cancellation, combined pipe copy, and combined event acknowledgement/rearming. Message wires are padding-free, alignment-one records with validated fields and transactional resource transfer.

The holder attaches Block files, RAM disks, and Vsock CIDs through `KLET_ATTACH_DEVICE` before startup. vOSTD supplies retained DMA frames, service entry, 256 virtual device IRQ lines, and a transport-cleanup hook. The image core owns slots through explicit host return and drains closed queues independently of frontend callbacks. The host pins grant pages against reclaim, retains them independently of grant mappings, and disables routes before detachment.

`RamDisk` validates whole transfers before copying and returns buffers before completion. It supplies a functional block device without Linux storage I/O. Its flush orders memory operations and does not promise power-loss durability.

## The Linux Block adapter

The safe backend validates ranges and permissions, admits one ordered queue, and sequences flushes after preceding writes. `BlockTarget` prepares retained-page vectors and completion state before submission. Eligible direct I/O starts inline with NOWAIT; splitting, unsupported paths, and temporary NOWAIT failures use reserved worker records. Flush runs `vfs_fsync` on a worker. Early callback and asynchronous-retry handoffs retain the submission record until the submitting call returns.

The Asterinas driver exports retained ranges from every DMA-pool variant and keeps each accepted BIO through completion. Eligible BIOs submit inline; others enter an ordered, unbounded stage. IRQ callbacks drain completions and wake the staging thread when capacity returns. [TypedIO Block](block.md) explains the ordering rule, retry states, and why the BIO caller contract prevents a bounded stage today.

The launcher accepts `ASTER_BLOCK` for an outer-Linux path, `ASTER_BLOCK_RO` for read-only attachment, and `ASTER_RAMDISK_MIB` for volatile disk capacity. The launcher attempts to open a file target with `O_DIRECT` and falls back when the open rejects that flag. Read-only policy applies independently of direct/buffered mode. Disk tests overwrite their target, so a supplied backing image must be disposable.

**Current limitation.** There is no target-exclusive-use policy, live geometry update, arbitrary sub-file extent, or copying fallback. The implementation has not resolved the general shared-byte access audit or supplied a power-loss durability oracle. Frontend staging remains unbounded. These items remain under [Block configuration and target contract](open-questions.md#block-configuration-and-target-contract) and [Cross-kernel byte access](open-questions.md#cross-kernel-byte-access).

## Pipes and Vsock

Host-owned pipes implement bounded reservations, direct tenant-memory copy, fault-prefix handling, close/reset, readiness snapshots, and one-shot byte-threshold notifications. Guest socket IRQ callbacks wake polling objects directly; host notifiers wake Linux wait queues. Both sides adaptively spin before sleeping, with a default ceiling of 20 microseconds.

The Vsock router supplies bounded CID and flow state, attempt epochs, posted receives, endpoint-bearing replies, and detach reset. The host character-device UAPI and helper programs are implemented. Guest stream sockets support connection setup, full-duplex I/O, vectored transfers, peek, poll/epoll, nonblocking operation, signal-aware waits, and shutdown.

`ASTER_VSOCK_CID` enables a guest attachment. `ASTER_VSOCK_SPIN=0` supplies the guest command-line setting `typedio_vsock_spin=0`. `ASTER_HOST_VSOCK_SPIN_US` selects the host module’s spin ceiling from 0 through 50 microseconds. Zero disables spinning on the corresponding side. The runner records these settings with its configuration.

**Current limitation.** The host permits one Vsock attachment per sandbox. Guest `MSG_WAITALL`, out-of-band data, ancillary transfer, `SIGPIPE` generation, and pipe resizing through socket options are not implemented. Host handshake expiry remains incomplete; cold host socket setup takes one global mutex; established I/O uses retained per-file connection handles. [TypedIO Vsock](vsock.md) describes the implemented behavior and links each remaining contract to [Open questions](open-questions.md).

## Measurement and acceptance

Run these commands from `kernelet/`. The test targets below build their fixtures and check explicit success markers, kernel diagnostics, teardown, and module unload. Earlier recorded integration runs passed on one and two vCPUs. The revised fixtures, including the 4 KiB block target and new split/peek/shutdown probes, still require QEMU validation; native tests use mocked Linux shims. Current benchmark results and their environment belong in [Performance results](performance-results.md).

| Target | Coverage |
|---|---|
| `make typedio-block-test` | One/two vCPUs, read-write/read-only, transport selftests, raw I/O, concurrent writers and flushes, bounds, ext2 fsync/remount, teardown |
| `make typedio-vsock-test` | One/two vCPUs, both connection directions, 16 connections, integrity, nonblocking I/O, poll/epoll, vectors, peek, faults, timeout, shutdown, peer loss, forced sandbox kill |
| `make -C endovisor/userspace qemu-test` | Host character-device loopback, bind/backlog limits, full-pipe pressure, poll, blocking wakeups, duplex I/O, EOF/EPIPE, unload |
| `make typedio-vsock-bench SMP=1` | Streams both ways at five sizes and 64-byte round trips; repeat with `SMP=2` |
| `python3 test/benchmark/run-asterinas-benchmarks.py OUTPUT WORKLOAD` | A workload of the Asterinas benchmark suite on a kernelet; the ext2 workloads (`fio`, `lmbench`, SQLite) run on a TypedIO Block disk |

The block fixture defaults to a disposable RAM-disk, regular-file, and 4 KiB VirtIO-disk matrix and can use `ASTER_BLOCK` for an external disposable Linux file/device. Image selftests exercise DMA ranges and direction permissions, IRQ registration lifetime, encoding rollback, duplicate tags, request/slot pressure, cancellation-result retention, and closed-queue retirement. The transport probe also submits 512-byte subpage I/O. Writable runs verify a 257-page BIO and a 33-segment BIO, a single completion for each, and a following flush when supported. The frontend selftest stages 384 writes under atomic-context guards, then submits a flush and verifies readback, exercising IRQ continuation beyond a single drain budget.

Native tests in `typedio/core/tests/` cover message validation, admission/rollback, pipe reservations and thresholds, quiet traffic without demand, terminal races, and return lifetimes. Backend tests cover range/status validation, flush sequencing, host loopback, guest-to-guest routing, endpoint transfer, stale attempts, and detach. Their mock C shims do not exercise Linux locks, memory accounting, file submission, or hardware interrupt timing.

The Vsock benchmark writes CSV results under `.build/typedio-vsock/bench-cpuN/`. Every benchmark mode initializes buffers before timing; fast mode omits pattern generation and verification; correctness fixtures verify contents separately. The native VirtIO comparison uses `endovisor/userspace/bench-virtio-vsock.sh`, the same guest benchmark source, and a Linux `AF_VSOCK` peer; its guest is standalone Asterinas or, with `GUEST=linux`, Linux. [Costs and validation](performance-and-validation.md#costs-and-validation) distinguishes confirmed outcomes from unmeasured costs and untested failure cases.

**Current limitation.** Passing workloads do not prove every reclaim race, allocation-failure path, cross-kernel byte-access rule, or accounting policy. Two-sandbox routing has native model coverage but no two-sandbox QEMU fixture. Multiple-connection scaling, sustained IRQ fairness, power-loss durability, and detailed cost attribution remain validation work. The unresolved contracts stay in [Open questions](open-questions.md), rather than being treated as prerequisites that the implementation already satisfied.
