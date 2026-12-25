# Open questions

TypedIO, Block, and Vsock are implemented. Attachment before startup, shared ABI records, DMA range export, pipe reservations, one-shot notifications, IRQ routing, and closed-queue retirement have concrete implementations. The remaining questions distinguish missing guarantees, compatibility extensions, and validation that ordinary workload tests cannot establish. The device chapters state the current behavior where each limitation applies.

## Observing or demanding buffer return

General completion remains independent of buffer return. A driver lending a long-lived pool has no public correlated return event identifying which entry can be reused. Decide whether to expose per-buffer return observation, gate completion on outstanding leases, or provide a completion owner tied to its buffers. Compulsory recall is separate: a cancellation mark or timeout cannot revoke storage still accessed by Linux.

The shipped Block adapter resolves its own ownership paths: preparation failure drops buffers before returning the completion policy; started I/O retains buffers and policy together and drops buffers before invoking `Completion::complete`. An unsplit request also drops its message before completion. The generic split API still permits a completer to publish `BackendDropped` while another owner retains buffers. Frame retention alone does not prevent BIO pool reuse after such a result. Framework enforcement for other backends remains open.

## Order, cancellation, and death

Accepted handlers run inline under a non-waiting per-queue admission gate; contenders receive `EAGAIN`. Block preserves accepted BIO order across inline submission and staging, and its closed queue counts against the single-queue limit until `RETIRE_QUEUE` succeeds. The implemented sequencer waits for earlier writes before flush and holds later work behind the barrier. These ordering and reopen mechanisms are no longer implementation gaps.

Cancellation is a mark on a request that has not completed. Completed, consumed, and unknown sequences return `ENOENT`, and a published result stays unchanged. Unstarted Block work checks the mark before issuing I/O; active I/O retains its buffers until completion. After `CANCEL` or `CLOSE_QUEUE` the framework calls `Backend::cancelled`, in which the Vsock router completes its cancelled posted receives. That callback must not sleep, so it cannot stop Linux I/O that is already in flight; whether a backend should be able to abort such I/O is undecided.

Detachment runs after carriers stop, disables routing, closes queues, revokes guest endpoints, and notifies backend policy without framework locks. It does not wait for leases or invoke guest destructors. A forgotten host owner still prevents reclamation; diagnostics and resource attribution remain part of the accounting question below.

## Cross-kernel byte access

A complete access contract for simultaneous host and guest byte access is still missing. OSTD VM I/O permits untyped-memory access, uses volatile copies, and leaves compatibility with other kernel access methods incompletely specified. The implemented host lease API uses opaque assembly copies and retained Linux page references without exposing shared-payload Rust slices. Those choices establish neither exclusivity nor compatibility with every other accessor.

Audit guest copies, scalar and atomic VM operations, tenant mappings, host pipe copies, and Linux file-target access under one contract. Include compiler instrumentation and filesystem/device layers. The file adapter currently accepts regular files and block devices without an audited-target allowlist; `IOCB_DIRECT` and worker execution are not a substitute for that audit. Define any required target restrictions or copying alternative, including its own safe shared-byte boundary and copy-back-before-completion rule. Functional tests and bandwidth measurements do not discharge this obligation.

## DMA range export

The export mechanism is implemented. Under the `kernelet` feature, `DmaBuffer::retained_range` covers Direct, Pooled, and Arena storage, composes offsets with checked arithmetic, and returns covering frames plus a relative byte range. The block frontend consumes that pair with `KletBuf::from_owned_segment` and separately retains the BIO to keep its pool suballocation. No export API design question remains for these variants.

Pinning also has an implemented exclusion rule: `grant_lock` protects lookup and page-reference acquisition against reclaim’s final pointer removal and grant-reference release; partial pin failure rolls back acquired references. Subsequent access uses stored page pointers. Remaining work is validation of nested pool offsets, partial-page boundaries, and pin/reclaim/teardown races, not invention of another range-export mechanism.

## Service and pipe ABI details

The queue/service ABI is implemented in `typedio/core/src/abi.rs`: operation numbers, fixed layouts, errors, limits, monotonic IDs, and bounded output modes are defined. `POP` copies before acknowledging records and consumes nothing on copy failure. `RETIRE_QUEUE` acknowledges complete closed-queue draining. `REARM` has a queue mode that acknowledges causes and tests remaining records atomically. Independent host/image version evolution remains unspecified; `KLET_VERSION = 0` and type digests require matching revisions rather than supplying a compatibility policy.

Control-pointer validation checks grant-data, image-segment, or retained-stack membership before a bounded fault-safe copy, including writable permission for image outputs. Buffer pinning separately requires backed grant data pages. The pipe reservation result names host-owned storage under separately transferred authority; it is not an arbitrary guest-supplied control address.

Pipe operation layouts, token authentication, endpoint-ID encoding, and readiness are defined in `typedio/core/src/abi.rs`. Active reservations block transfer; matching commit/cancel releases a claim; endpoint IDs become usable after successful `POP`. The remaining pipe ABI issue is reporting an output-copy fault after `PIPE_COPY` has already committed, discussed below. Define resource eligibility by transfer direction: discovery configuration must be replayable and resource-free, while request buffers and reply endpoints need their respective hooks.

The host capture buffer and pop-output record are allocated at queue opening. Message wires have alignment one, no padding, initialized inactive bytes, and transactional resource hooks; the derive works in protocols that forbid unsafe code. Configuration encoding rejects resources without a transfer destination. Request/reply direction eligibility is still checked only when a value uses its resource hooks, not for every possible variant at protocol admission. Decide whether direction-specific traits or admission checks are needed. Also measure worst-case stack use of local typed wires, image `PopOut`, and reply encode/decode paths; preallocating capture storage alone does not bound every transient stack copy.

## Pipe finalization and readiness

Guest user-memory reads, including vectors, report an already copied prefix when close/reset rejects commit. Host reads and the image’s kernel-memory fallback instead return the commit error. Decide whether all application-facing reads should use the same partial-result rule, and add a deterministic close/reset-during-copy test for both sides. Producer publication failure remains an error because copied but unpublished bytes were never sent.

`PIPE_COPY` finalizes before copying its output record back. A failure of that final copy returns `EFAULT` after the pipe may already have advanced; retry is not transactional as it is for `POP`. The safe image wrapper retains valid output storage, but the raw service contract should state the committed-side-effect rule explicitly or provide a way to recover the result.

Readiness snapshots, one-shot thresholds, reservation-release checks, sticky terminal state, and deferred storage freeing are implemented. Guest and host poll both report `OUT` for transmit capacity or transmit terminal state, and native host tests cover the shutdown combinations and reset. The guest side has no equivalent matrix test across half-close, reset, and drained EOF.

## IRQ context and route retirement

The callback context is settled: vOSTD supplies a default synthetic `TrapFrame`, not saved registers. Binding retains line ownership, dispatch captures the owner while claiming a bit, callback removal synchronizes through the callback lock, and final release clears pending state before reuse. Closed queues have a reserved cleanup route and bounded IRQ/timer passes through `RETIRE_QUEUE`.

Remaining work is validation and scheduling policy. Stress publication during unbind and line reuse across vCPUs, and measure callback-removal latency. The block callback drains a bounded batch but can immediately raise another continuation. Define and measure the aggregate IRQ-service budget needed to prevent a continuously busy source from delaying tasks or other lines. A per-pass record bound alone does not establish a time bound.

## Block configuration and target contract

`BlockConfig`, status mapping, empty-request rejection, conservative alignment, short-I/O failure, NOWAIT fallback, and prepared completion/worker ownership are implemented. Flush reports its own result without explicitly aggregating earlier write errors; RAM-disk flush orders volatile copies only. These are settled behaviors, not pending protocol definitions.

The holder grants a file reference and read-only policy, with no exclusive-use or sub-file-extent contract. Define the supported behavior when another actor writes, truncates, resizes, or removes the backing resource. Immutable discovery data does not freeze that resource. Target eligibility still needs the shared-byte access audit; no bounce-buffer fallback exists for an incompatible target.

Frontend staging is unbounded because current BIO callers turn refusal into an I/O error; a bounded stage caused `fsync` to return `EBUSY`. A bounded alternative needs a caller-visible retry/backpressure contract that preserves accepted order, including writes before flush. Measure staged BIO retention separately from the fixed pending table and host queue.

Fault injection still needs to cover early callbacks, asynchronous NOWAIT `EAGAIN`, preparation failure, cancellation around barriers, and teardown with active I/O. Persistence needs a power-loss or controlled volatile-cache oracle beyond readback/remount. Decide whether applications need a stronger aggregation of preceding write failures than the current per-request result contract supplies.

## Vsock limits and host UAPI

Defaults, fixed-width ioctl layouts, accepted-descriptor flags, nonblocking connect observation, device-node permissions, ephemeral ports, and pipe-capacity selection are implemented. Both directions use the smaller peer capacity, defaulting to 1 MiB. The accepting control’s accounting scope pays for pipe allocation. Host applications use `/dev/klet-vsock`; unchanged host `AF_VSOCK` programs are not supported by that interface.

The guest uses only its first attachment. Define selection and wildcard binding across multiple attachments before exposing that capability. The holder can choose a CID but cannot tune flow limits or pipe capacity through the UAPI, and there is no per-peer access policy beyond device-node and attachment authority.

Guest `MSG_WAITALL`, out-of-band semantics, ancillary transfer, and `SIGPIPE` generation remain unsupported. Buffer-size options do not resize rings. Specify whether unsupported message flags should be rejected instead of ignored, and which compatibility additions are required. Host waits are signal-interruptible but have no timeout-setting ioctl; callers currently need nonblocking I/O and external polling deadlines.

## Vsock connection retirement

Attempt epochs and increasing sequences prevent stale offers after CID reuse. Duplicate address-pair offers are rejected rather than implementing simultaneous open. One router lock serializes connection transitions; reset removes matching queued events, closes pipes, and releases flow credits. These mechanisms replace the former open questions about IDs, duplicate controls, and basic terminal storage.

The guest expires handshakes after 30 seconds, but the host router has no independent expiry timer. A stalled live guest can retain a host connect attempt until close or detach. Define a bounded progress mechanism for that case without requiring a dead or stalled peer to send another control.

Failed or abandoned endpoint replies reset surviving pipes, but reply encoding failure does not directly notify the router. Closed/reset flow records are reaped on later control processing rather than promptly on every transfer failure. A guest receive completion with a framework transfer error also lacks the flow correlation needed for immediate setup failure and relies on attempt expiry. Decide whether the framework needs a delivery-failure callback or the router needs independent retirement work.

Terminal events remain bounded while a live guest stops posting receives. This deliberately backpressures later admission. Specify whether independent retirement should preserve such terminal results, discard them after a deadline, or require an explicit acknowledgement. None of those policies can free pipe storage while a reservation still accesses it.

## Notifications, spinning, and scalability

One-shot demand and bounded adaptive spinning are implemented. The measured benefit assumes a peer can run on another CPU. Measure CPU cost, tail latency, fairness, and throughput when peers share a CPU, many guest tasks are runnable, or many connections compete. The current per-direction estimate is advisory, and repeated waits can consume more than one spin window during a call. Tune thresholds and windows from those workloads before treating the defaults as generally optimal.

Every host socket lookup uses one global router mutex, even though copying uses independent direction locks outside that mutex. Measure contention before choosing per-socket retained handles, indexed lookup, or finer-grained routing locks. Control transitions must remain ordered and socket/file lifetime must remain independent of concurrent lookup.

The 256-line instance pool is shared by control queues, queue cleanup, block disks, and established guest connections. Test resource exhaustion with mixed devices and decide whether connection IRQ sharing is worthwhile. Per-context flow limits alone do not guarantee that every advertised flow can obtain a distinct guest line.

## Accounting and deferred cleanup

Memory accounting and interrupt-safe freeing are implemented in part. Attachment/service calls select the sandbox’s memory group; deferred closures and Block workers retain and restore that group. Dynamic host allocations contain reserved free-work records and module references, and the module work queue synchronizes final cleanup. Queue records, page arrays, return rings, Block continuations, and pipe capacities have concrete bounds. These mechanisms no longer require a fallible allocation on their final-release paths.

Define complete worker CPU and Linux I/O attribution, a host-wide retained-byte policy across repeated sandbox creation/death, and a holder-visible resource report. Count unique retained pages separately from overlapping lease references and reserved virtual extent. Pipe allocation uses the creating call’s active accounting scope; it has no explicit split-charge policy for two peers. Existing memory-group charging does not supply those policies.

The Asterinas block frontend accepts BIOs into an unbounded stage because callers treat refusal as I/O failure; bounding the host queue does not bound that image memory. Define end-to-end BIO backpressure before imposing a finite stage again. Forgotten requests, leases, or reservations still have no reclamation deadline.

Host Vsock I/O looks up every socket under one global router mutex before retaining its connected object. Payload copying has separate direction locks, but repeated lookups can serialize unrelated connections, including adaptive retry loops. Measure multi-connection contention and decide whether indexed or partitioned lookup ownership can remove that limit without weakening close/detach synchronization.
