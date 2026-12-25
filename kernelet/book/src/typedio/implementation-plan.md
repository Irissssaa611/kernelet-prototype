# Implementation plan

TypedIO remains proposed. Implement the foundation and memory-backed disk first, then the Linux file-backed Block adapter, pipes and Vsock, and measurement. Each phase must preserve the native Asterinas build as well as the kernelet build. The endovisor, host tools, and images must be rebuilt from the same revision; `KLET_VERSION` stays `0` during prototyping, and protocol digests do not make mismatched service tables compatible.

## Foundation and the memory-backed disk

1. Establish the crate boundary. `typed_io` has `image` and `host` features, exactly one enabled in a real build. Its image half depends on vOSTD and is trusted image code; its host half is trusted endovisor code. Shared protocols and safe backends forbid unsafe code, and Asterinas frontends remain safe Rust. Keep the dependency direction acyclic: vOSTD supplies primitive services and IRQ hooks without depending back on the image core. Add the derive, protocol, backend, and host-library crates, directory documentation, and offline build integration.
2. Build the host bridge. The existing `endovisor/Makefile` builds C and assembly. Compile the proposed `typed_io_hostlib` static library for `x86_64-unknown-none`, combine it into one relocatable object, localize all symbols except `tio_` entry points, and link it into the module with an explicit Kbuild copy rule. Use C shims for Linux APIs and opaque host-owned records across C/Rust calls. The selected integration does not require Linux `CONFIG_RUST`.
3. Define the matching service ABI and attach path before connecting drivers. Append one `typed_io` service to C’s `klet_services` and Rust’s `Services`. Keep operation numbers and wire layouts in one shared definition. Implement discovery, stored configuration, queue opening/closing, submission, pop, cancellation, and notification operations with checked IDs, bounded copies, and negative-errno errors. Extend `KLET_ATTACH_DEVICE` for Block files, a charged RAM disk, and unique Vsock CIDs; derive configuration in the backend constructor before startup. Update holder helpers and launcher configuration.
4. Implement message transfer and reservations. Generate `Message::encode`/`decode`, canonical type digests, supported fixed-width leaves and bounded containers, and the 4096-byte wire limit. Encode borrows the request, reserves image slots, and can roll back without changing the original value. Host decode uses a private snapshot, validates every field, and resolves all resources before acceptance. Test the derive in safe protocol crates, including inactive-field initialization and partial failures.
5. Implement vOSTD DMA storage and page leases. Mirror OSTD’s DMA APIs over `USegment`, including the current coherent type, and provide the range export needed for all DMA-pool variants. Image slots retain frame references; host slots preallocate bounded page-pointer arrays. Add synchronization that makes page lookup plus reference acquisition atomic against balloon reclaim and teardown. Access retained pages through host mappings rather than the original grant address. Resolve the shared-byte access contract before treating copy helpers as safe.
6. Implement lifecycle and resource bounds. Queue open reserves request/completion storage, buffer slots, and return records. Submission runs `handle` inline in per-queue order without a framework lock; handlers may start asynchronous I/O but must defer operations that wait for completion. Add fallible `defer`, `is_cancelled`, and once-per-caller `detached`. Detach after carriers stop and before grant-page release; retain host pages and module references until work ends without delaying sandbox teardown. Implement live-queue return processing and retention of closed-queue records, with all completion/drop paths nonallocating and interrupt-safe. Connect autonomous closed-queue draining in the IRQ milestone below.
7. Exercise a polling RAM disk and delayed test backend. The RAM disk needs no Linux block-device submission adapter, but still exercises trusted host byte access, leases, queue lifetime, and completion. Prevalidate complete transfers before copying. A delayed backend separately returns buffers before and after replies and across instance death. Use live polling queues first; test queue-drop cleanup after the IRQ milestone. Verify rollback, page reclaim, accounting, and absence of callbacks into dead instances before adding real storage.
8. Implement IRQ-driven integration. Add vOSTD `IrqLine`, the boot-supplied four-word pending-lines record, publication-before-raise ordering, last-bind/rearm target selection, dispatch through `irq::enter`, and the rearm handshake. Close the callback-context, route-reuse, and closed-queue continuation gaps. Run closed-queue return tests without frontend callbacks. Register the Asterinas Block frontend, retain current BIO/pool ownership, and make the RAM disk discoverable and mountable through the normal boot path.

*Proposed host Rust build parameters. Kernel memory routines must resolve to Linux’s symbols, so the build does not enable `compiler-builtins-mem`.*

```sh
export RUSTFLAGS="-C relocation-model=static -C code-model=kernel -C no-redzone=y -C panic=abort -Zplt=yes"
cargo build --offline --target x86_64-unknown-none \
    -Zbuild-std=core,alloc,compiler_builtins -p typed_io_hostlib
```

Combine the archive with `ld -r --whole-archive`, then use `objcopy` to localize non-entry symbols. Use an explicit Kbuild rule for the prebuilt object; do not rely on the external module’s `_shipped` convention. Validate relocations and module load/unload in the project Linux build, not merely archive creation.

The host library supplies a kernel-backed allocator and panic handler. Allocations use `kvmalloc`/`kvfree`-class shims with accounting where appropriate; bounded framework paths use fallible reservation and cannot panic on ordinary exhaustion. Host Rust panics call Linux’s panic path and never unwind. Allocation flags do not by themselves settle deferred-work cgroup attribution or interrupt-context deallocation; those [contracts](open-questions.md#accounting-and-deferred-cleanup) need explicit implementation and tests.

*Proposed appended service entry; this is one multiplexed service, not a Rust call across the image boundary.*

```c
s64 (*typed_io)(u64 op, u64 a0, u64 a1, u64 a2, u64 a3);
```

The C service enters through `klet_svc_body` on the submitting carrier’s Linux stack and calls the Rust dispatcher with authenticated instance/vCPU identity. Validate copied pointer ranges as well as lengths and IDs. Queue opening may sleep and requires an eligible caller; completion, return, and notification operations remain bounded and non-sleeping. Exact operation records and rollback at every copy failure are part of this milestone, not something to infer separately in each driver.

## The Linux Block adapter

Implement `BlockTarget` over a retained file reference. Walk each lease’s page list into bounded `bio_vec` entries, create an `ITER_BVEC` iterator and callback-bearing `kiocb`, and invoke the file’s read/write iterator. Use asynchronous direct I/O for eligible `O_DIRECT` targets; execute blocking file paths and `vfs_fsync` on workers. Audit target access compatibility and handle immediate completion, short I/O, allocation failure, and teardown.

Complete the safe sequencer before durability tests: preserve frontend staging order, record writes before starting them, wait for preceding writes before flush, and hold later writes until the flush ends. Drop buffers before calling `done`, and make the callback and sequencer continuation safe in interrupt context. Test regular files and block devices separately, then mount a filesystem through the frontend and exercise current page-cache writeback. The RAM disk’s flush is not a durability oracle.

## Pipes and Vsock

Implement charged host pipe storage, reservation services, local image VM copies, host user-copy adapters, close/reset, side-effect-free readiness, and both IRQ and host-notifier routes. Settle close-versus-copy result semantics before exposing socket syscalls. Test partial faults, wraparound, forgotten reservations, peer death, and poll-only waiters independently of Vsock.

Implement the safe CID router, bounded flow handshake, posted receives, endpoint-bearing replies, and detach cleanup. Define error transitions and terminal-event retirement, including reply-encoding failure. Add the host character-device interface and helper tool, then the kernelet-feature Asterinas stream frontend and syscall/boot integration. Validate the complete host-server/guest-client sequence, guest-to-guest streams, nonblocking I/O, poll/epoll, signals, shutdown, and full-duplex operation.

## Measurement and acceptance

Run the [validation matrix](performance-and-validation.md#costs-and-validation) before timing. Preserve the repository’s formatting, lint, book, native-build, and kernelet test checks. Run kernel and integration tests in the project development container with KVM where required; a successful compile is not a QEMU test result.

Measure matched Block and Vsock paths only after their semantics agree with the comparison backend. Report inline versus worker cost, payload copies, service/IRQ/wakeup counts, retained memory, latency distributions, and throughput. Add batching or combined pipe operations only when the measured bottleneck justifies their extra contract. Unsupported access patterns remain unsupported until their audit succeeds.
