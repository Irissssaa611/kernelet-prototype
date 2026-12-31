# Open questions

These questions cover missing guarantees, compatibility extensions, and validation beyond ordinary workload tests. The device chapters define current behavior.

## Observing or demanding buffer return

General completion remains independent of buffer return. A driver lending a long-lived pool has no public correlated return event identifying which entry can be reused. Decide whether to expose per-buffer return observation, gate completion on outstanding leases, or provide a completion owner tied to its buffers. Compulsory recall is separate: a cancellation mark or timeout cannot revoke storage still accessed by Linux.

[Block’s completion contract](block.md) resolves its own buffer lifetime, but the generic split API does not enforce that contract for every backend.

## Order, cancellation, and death

Should a backend be able to abort Linux I/O already in flight? The [current cancellation contract](requests-and-completions.md) only marks work and invokes a bounded callback. Forgotten host owners can still retain resources after detach; [accounting and deferred cleanup](#accounting-and-deferred-cleanup) needs diagnostics for them.

## Cross-kernel byte access

A complete access contract for simultaneous host and guest byte access is still missing. OSTD VM I/O permits untyped-memory access, uses volatile copies, and leaves compatibility with other kernel access methods incompletely specified. The implemented host lease API uses opaque assembly copies and retained Linux page references without exposing shared-payload Rust slices. Those choices establish neither exclusivity nor compatibility with every other accessor.

Audit guest copies, scalar and atomic VM operations, tenant mappings, host pipe copies, and Linux file-target access under one contract. Include compiler instrumentation and filesystem/device layers. The file adapter currently accepts regular files and block devices without an audited-target allowlist; `IOCB_DIRECT` and worker execution are not a substitute for that audit. Define any required target restrictions or copying alternative, including its own safe shared-byte boundary and copy-back-before-completion rule. Functional tests and bandwidth measurements do not discharge this obligation.

## Service and pipe ABI details

Independent host/image version evolution remains unspecified. [Discovery and configuration](discovery-and-configuration.md) currently requires matching revisions; `KLET_VERSION = 0` and type digests are not an independent compatibility policy.

Define resource eligibility by transfer direction: discovery configuration must be replayable and resource-free, while request buffers and reply endpoints need their respective hooks. Eligibility is checked only when a value uses those hooks, not for every possible variant at protocol admission. Decide whether direction-specific traits or admission checks are needed. Measure worst-case stack use of typed wires and encode/decode paths as well as reserved transport storage.

## Pipe finalization and readiness

Guest user-memory reads, including vectors, report an already copied prefix when close/reset rejects commit. Host reads and the image’s kernel-memory fallback instead return the commit error. Decide whether all application-facing reads should use the same partial-result rule, and add a deterministic close/reset-during-copy test for both sides. Producer publication failure remains an error because copied but unpublished bytes were never sent.

`PIPE_COPY` finalizes before copying its output record back. A failure of that final copy returns `EFAULT` after the pipe may already have advanced; retry is not transactional as it is for `POP`. The safe image wrapper retains valid output storage, but the raw service contract should state the committed-side-effect rule explicitly or provide a way to recover the result.

Readiness snapshots, one-shot thresholds, reservation-release checks, sticky terminal state, and deferred storage freeing are implemented. Guest and host poll both report `OUT` for transmit capacity or transmit terminal state, and native host tests cover the shutdown combinations and reset. The guest side has no equivalent matrix test across half-close, reset, and drained EOF.

## IRQ context and route retirement

Remaining work is validation and scheduling policy. Stress publication during unbind and line reuse across vCPUs, and measure callback-removal latency. The block callback drains a bounded batch but can immediately raise another continuation. Define and measure the aggregate IRQ-service budget needed to prevent a continuously busy source from delaying tasks or other lines. A per-pass record bound alone does not establish a time bound.

## Block configuration and target contract

The holder grants a file reference and read-only policy, with no exclusive-use or sub-file-extent contract. Define the supported behavior when another actor writes, truncates, resizes, or removes the backing resource. Immutable discovery data does not freeze that resource. Target eligibility still needs the shared-byte access audit; no bounce-buffer fallback exists for an incompatible target.

Frontend staging is unbounded because current BIO callers turn refusal into an I/O error; a bounded stage caused `fsync` to return `EBUSY`. A bounded alternative needs a caller-visible retry/backpressure contract that preserves accepted order, including writes before flush. Measure staged BIO retention separately from the fixed pending table and host queue.

Requests with more pages than the target accepts segments always fail their NOWAIT attempt and repeat on the worker, as [the Block chapter](block.md#safe-host-submission) records. Decide between joining adjacent pages into multi-page vector entries and routing such requests to the worker directly, and measure both.

Fault injection still needs to cover early callbacks, asynchronous NOWAIT `EAGAIN`, preparation failure, cancellation around barriers, and teardown with active I/O. Persistence needs a power-loss or controlled volatile-cache oracle beyond readback/remount. Decide whether applications need a stronger aggregation of preceding write failures than the current per-request result contract supplies.

## Vsock limits and host UAPI

The host permits one Vsock attachment per sandbox. Define selection and wildcard binding before supporting several attachments. The holder can choose a CID but cannot tune flow limits or pipe capacity through the UAPI, and there is no per-peer access policy beyond device-node and attachment authority.

Guest `MSG_WAITALL`, out-of-band semantics, ancillary transfer, and `SIGPIPE` generation remain unsupported. Buffer-size options do not resize rings. Specify whether unsupported message flags should be rejected instead of ignored, and which compatibility additions are required. Host waits are signal-interruptible but have no timeout-setting ioctl; callers currently need nonblocking I/O and external polling deadlines.

## Vsock connection retirement

The guest expires handshakes after 30 seconds, but the host router has no independent expiry timer. A stalled live guest can retain a host connect attempt until close or detach. Define a bounded progress mechanism for that case without requiring a dead or stalled peer to send another control.

Failed or abandoned endpoint replies reset surviving pipes, but reply encoding failure does not directly notify the router. Closed/reset flow records are reaped on later control processing rather than promptly on every transfer failure. A guest receive completion with a framework transfer error also lacks the flow correlation needed for immediate setup failure and relies on attempt expiry. Decide whether the framework needs a delivery-failure callback or the router needs independent retirement work.

Terminal events remain bounded while a live guest stops posting receives. This deliberately backpressures later admission. Specify whether independent retirement should preserve such terminal results, discard them after a deadline, or require an explicit acknowledgement. None of those policies can free pipe storage while a reservation still accesses it.

## Notifications, spinning, and scalability

One-shot demand and bounded adaptive spinning are implemented. The measured benefit assumes a peer can run on another CPU. Measure CPU cost, tail latency, fairness, and throughput when peers share a CPU, many guest tasks are runnable, or many connections compete. The current per-direction estimate is advisory, and repeated waits can consume more than one spin window during a call. Tune thresholds and windows from those workloads before treating the defaults as generally optimal.

Measure contention in the [current router locking scheme](vsock.md#data-path-and-waiting-policy) during concurrent connection setup and teardown. Established I/O now uses retained per-file connection handles. Evaluate indexed cold lookup or finer-grained routing locks only with measurements, preserving control ordering and close/detach synchronization.

The 256-line instance pool is shared by control queues, queue cleanup, block disks, and established guest connections. Test resource exhaustion with mixed devices and decide whether connection IRQ sharing is worthwhile. Per-context flow limits alone do not guarantee that every advertised flow can obtain a distinct guest line.

## Accounting and deferred cleanup

Define complete worker CPU and Linux I/O attribution, a host-wide retained-byte policy across repeated sandbox creation/death, and a holder-visible resource report. Count unique retained pages separately from overlapping lease references and reserved virtual extent. Pipe allocation uses the creating call’s active accounting scope; it has no explicit split-charge policy for two peers. Existing memory-group charging does not supply those policies.

Forgotten requests, leases, or reservations still have no reclamation deadline.
