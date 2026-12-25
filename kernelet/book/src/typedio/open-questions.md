# Open questions

The attachment source, crate packaging, and ordinary frame-reference release are decided. The holder attaches devices before startup through `KLET_ATTACH_DEVICE`; the backend constructor derives immutable configuration from the resource and holder parameters. The trusted `typed_io` image half depends on vOSTD, and its trusted host half links into the endovisor. Image buffer slots retain `USegment` frame references, whose release is legal in any context. Live queues process returns through pop/cancel; vOSTD’s IRQ path processes returns for closed queues.

The remaining questions below distinguish required contracts from optional extensions. They must not be hidden by treating proposed interfaces as implemented guarantees.

## Observing or demanding buffer return

Should the framework expose or enforce return of a particular buffer? General requests may finish before their buffers return. A driver lending a long-lived receive pool may need a correlated return event; silently releasing frame references does not tell it which pool entry can be reused. Compulsory recall is a separate question: cancellation or timeout cannot revoke storage while Linux I/O still accesses it.

Block already requires quiescence before normal completion. `BlockTarget` drops its buffers before invoking `done`, so its ordinary paths satisfy that contract. The common framework does not gate completion on lease count. After `into_parts`, dropping a completer publishes `BackendDropped` even if an adapter still owns buffers. A completion flag saying “not returned” would not by itself let the frontend finish safely; it would also need a later correlated event.

Resolve whether Block needs framework-gated completion, a completion owner that cannot terminate before its buffers, or another explicit return-observation contract. The initial adapter must retain its completion obligation through every I/O/error path meanwhile. Return notification for arbitrary posted pools and compulsory recall need not delay Block once its own quiescence contract is enforceable.

## Order, cancellation, and death

Per-queue order is known: `handle` runs inline in submission order. `AcceptedRequest::is_cancelled` and `Completer::is_cancelled` expose the cancellation mark. `Backend::detached(caller)` runs once after the caller’s carriers stop. These decisions remove the need to reconstruct order from arbitrary worker dispatch.

What cancellation depth and progress guarantee remains? Define outcomes for backend-held, deferred, submitted, already completed, consumed, and unknown requests, including repeated cancellation and completion races. A held Vsock receive may never recheck `is_cancelled` unless another event runs backend code. Queue closure while an instance is alive is not instance detachment; specify how it releases held receives and queued work. Polling a mark is not a lifecycle notification.

Specify synchronization among concurrent handlers on different queues, callbacks, detach, and attachment destruction. Notice delivery must not require free request credits or wait for a dead frontend. Block prohibits reopening until the old queue is quiescent; implement that cutoff atomically with queue retirement. Frontend staging must preserve successful enqueue order before host admission.

Conforming backends terminate unstarted work and release buffers when active I/O ends. A notice cannot force a backend that forgot a handle to cooperate. Forgotten leases retain their pages and charges; the framework must expose their accounting without retaining unrelated grant pages or waiting for them during sandbox teardown.

## Cross-kernel byte access

What common access contract makes simultaneous host and guest byte access sound? The current `../ostd/src/mm/io/mod.rs` permits access to untyped memory through its VM APIs and explicitly leaves compatibility with other kernel access methods unspecified. Its infallible copy implementation uses `volatile_copy_memory` and documents a data-race limitation. A host assembly-copy routine or Linux page reference alone does not settle this interaction.

Audit guest copies, scalar and atomic VM operations, tenant mappings, host copies, and Linux file-target accesses under one contract. Do not construct Rust slices or references to concurrently mutable shared payload merely because a page is pinned. The proof must cover host-owned pipe storage as well as leased grant pages. `IOCB_DIRECT` and worker execution do not establish compatibility for every filesystem, stacked target, fallback path, or instrumentation hook. Define supported targets and reject unaudited paths until this contract is established; a copying fallback would need its own safe shared-byte boundary.

## DMA range export

How does a safe frontend export the current DMA-pool variants? `KletBuf::new(&DmaStream, range)` and `from_coherent` clone frame references, but `BioSegment::dma_slice()` supplies a `DmaBuffer`. Direct streams, pooled segments, and arenas require different offset translation. `DmaSegment::storage()` already exposes a segment slice; `DmaArena` does not expose its backing stream or retained frame range.

Specify a checked export that retains untyped frames through every supported variant, composes nested slice/pool offsets exactly once, and does not admit arbitrary integer addresses as authority. Keep the `SubmittedBio` to retain pool-suballocation ownership independently. The goal of compiling existing BIO/pool users unchanged is compatible with preserving their API, but does not itself provide this missing export hook.

Host acceptance must synchronize page lookup and `get_page` with reclaim and teardown. Current `klet_mem_reclaim` seals entries with atomic transitions; there is no existing grant lock that can simply be reused for the complete transaction. Identify the new synchronization and lock ordering, including partial-pin rollback and teardown. Retaining pages does not retain the grant mapping: host access must always use the stored page pointers.

## Service and pipe ABI details

The multiplexed service signature and operation families are selected, but exact fixed layouts are still needed for queue options, pop output, errors, notification arguments, and pipe reservation results. Define field widths, alignment, bounded output sizes, source/endpoint identity reuse, and rollback when an output copy fails after state changed. Put these definitions in one shared ABI module and test C/Rust agreement; prototype version equality is insufficient.

A fault-safe kernel copy only prevents a fault from crashing the host. It does not prove that an address belongs to the submitting instance. Service pointer validation must enforce authorized image/grant/stack or explicitly transferred pipe ranges as appropriate, including output pointers. The pipe reservation result deliberately names host-owned memory, so distinguish that returned authority from arbitrary guest-supplied addresses.

Specify the readiness-query encoding, reservation authentication, commit/cancel ownership, endpoint transfer with an active reservation, and per-call drain budgets. The host cannot trust a guest-supplied reservation range or progress count to enlarge its authority. Define resource eligibility by transfer direction: discovery configuration must be replayable and resource-free, while request buffers and reply endpoints need their respective hooks.

The 4096-byte private wire snapshot needs bounded storage whose stack cost is known. Generated wire types also need a precise padding/initialization contract, not merely valid-zero fields. The derive must work under `forbid(unsafe_code)` and encode/decode must roll back partial resource transfers without running accepted-resource drop behavior prematurely.

## Pipe finalization and readiness

What syscall result follows reset or closure after a successful payload copy but before commit? Producer bytes rejected at publication cannot count as sent. A consumer may already have changed application memory; define whether that prefix counts as a partial read and ensure finalization cannot duplicate it on retry. Define error precedence, finalization after graceful consumer closure, zero-byte operations, and idempotent control transitions. Finalization must release the reservation even on rejection.

Separate data/space readiness from serialization of a role. A contended reservation needs a release wake even after zero-byte commit or cancellation. Treating every uncontended reserve/commit pair as a false-to-true readiness edge would generate continual notifications under poll interest. Choose the precise contention rule while preserving registration-before-check and the side-effect-free snapshot. Fix terminal-event names and socket poll-flag combinations across half-close, full close, reset, and drained EOF.

Pipe storage is a host mapping whose final free may require a sleepable context. Specify a bounded, pre-reserved cleanup handoff from interrupt-safe endpoint/control drops. Reservation records must outlive faulting host copies and remain reclaimable after their guest carriers stop, without invoking guest destructors.

## IRQ context and route retirement

What `TrapFrame` does the OSTD-compatible callback receive? Current vOSTD dispatch has no complete frame on synchronous drains. Specify which fields are valid on asynchronous delivery and what synchronous delivery supplies; do not present a synthetic frame as a captured register set.

The pending-lines record has only 256 bits, shared across the instance. It carries no binding generation. Define unbinding, callback removal, in-flight dispatch synchronization, and line-number reuse so an old bit cannot invoke an unrelated replacement callback. State whether unbinding can wait and in which contexts. The last-bind/rearm vCPU is a notification target, not strict callback affinity, because another vCPU can drain the shared record first.

Closed queues have a selected cleanup owner, but its IRQ integration still needs a bounded implementation: registration without a dependency cycle, retained routes after frontend callback removal, a drain budget, continuation when more returns remain, and final release of both queue halves. Cleanup cannot stop merely because no live queue calls pop, nor spin indefinitely in one top half.

## Block configuration and target contract

Complete `BlockConfig` and `BlockStatus`: flush capability, empty data requests, direct-I/O alignment beyond logical-block size, short-I/O policy, and precise errors. Current `BlockDeviceMeta` cannot advertise every restriction. Choose initial supported targets and reject-versus-split behavior for oversized or misaligned BIOs. The holder supplies a file and read-only flag; arbitrary authorized sub-file extents are not yet encoded in the attachment UAPI.

Define file sharing/exclusive-use policy and behavior after truncation, device removal, or capacity change. Immutable discovery data does not freeze the backing resource. `O_DIRECT` requests direct I/O; it does not prove asynchronous behavior or safe shared-byte access across every layer. The adapter must know when to defer a potentially blocking path and which target paths are eligible at all.

The file iterator owns lower-level BIO splitting. Specify the adapter’s bounded vector allocation, immediate-versus-queued completion ownership, and exactly-once finalization under inline callbacks and allocation failure. Completion may run in interrupt context: `done` cannot take a sleeping sequencer mutex, free sleepable storage, or allocate a work item to start the next flush. Reserve or otherwise guarantee the continuation and cleanup resources before they become necessary. A generic fallible `defer` call in completion is not such a guarantee.

Define whether flush reports its own result or aggregates earlier write errors, cancellation of a waiting/active flush, and the guarantee made by the memory-backed test disk. Prior failed writes cannot become successful merely because a later flush succeeds. No-volatile-cache targets differ from targets that cannot supply the requested persistence guarantee. Durability tests need an oracle beyond read-after-write.

## Vsock limits and host UAPI

Configuration must fix defaults and bounds for flows, pipe capacity, control queues, and event storage. Specify capacity selection between unequal peers and who pays for each pipe and terminal record, including a host-to-guest connection. Multiple sockets are required; wildcard attachment selection and CID/port reservations, loopback, and ephemeral-port allocation need explicit rules. The common queue ABI has no send/receive role field; either define one or validate operations without assuming it exists.

The host interface is `/dev/klet-vsock` with bind/listen/accept/connect/shutdown/getname ioctls and read/write/poll. Define numeric ioctl encodings, address layouts, access permissions, accepted-fd nonblocking/CLOEXEC flags, nonblocking-connect completion/error observation, timeout behavior, and exact errno mappings. Cover descriptor installation and user-copy failure after connection establishment. Host notifier registration must synchronize with file release and Linux wait-queue registration; no host wake may depend on a guest worker.

## Vsock connection retirement

Define the attempt-ID allocator, exhaustion, simultaneous open, duplicate controls, and bounded retirement lifetime. A connection’s ordering must include both peers’ queues, endpoint delivery, shutdown, reset, and detach. Per-queue inline dispatch alone does not serialize both sides of a flow.

Define deterministic errors and terminal delivery for listener refusal, pipe allocation failure, local cancellation, and endpoint installation failure. `Reset` currently carries no reason. Failed reply encoding publishes `ReplyTransfer` and drops resources without returning failure to the backend; explain how the other peer and backend learn that an `Established` delivery failed after the other side succeeded.

Specify how reset merges or supersedes pending events and releases backlog/flow credits even if a peer never posts another receive. Bounded terminal space must have a concrete reservation and retirement rule. A timeout may retire protocol state but cannot free a pipe still used by a reservation.

## Accounting and deferred cleanup

Inline handlers run in carrier process context, but deferred file operations, flushes, finalization, and host endpoint I/O can run elsewhere. Define memory, CPU, and I/O attribution to the originating sandbox, retention of its accounting identity after death, and host-wide limits. `__GFP_ACCOUNT` alone does not select the intended cgroup on a worker; the current balloon code explicitly selects an active memory cgroup for assignment.

Bound page-pointer arrays, request/completion/return storage, closed queues, pipe mappings, deferred work, and adapter records before accepting ownership. Count unique retained pages separately from overlapping lease references and reserved address space. Specify interrupt-safe versus sleepable deallocation for every final drop, module-unload references, and allocation-free failure publication. Provide a holder-visible diagnostic for outstanding resources; no chosen diagnostic interface currently follows just from saying that leaked resources remain charged.
