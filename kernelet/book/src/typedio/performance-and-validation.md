# Performance hypotheses and validation

TypedIO’s performance is now measured, but the measurements answer specific workload questions. They do not isolate every mechanism’s cost or establish universal superiority over VirtIO. [Performance results](performance-results.md) reports the environment, comparisons, and results; this chapter records what those observations establish and what remains to validate.

## Lessons from Kernelet Vsock

The [earlier experiment](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/book/src/design-proposals/2026-11-06-kernelet-vsock.md#profiling-and-the-reviewed-optimization) compared three notification policies, numbered **0, 1, and 2** in the implementation. The following medians come from 14 benchmark runs per case of serialized tenant echo, counting payload in both directions, with 64 KiB rings. They measure Kernelet Vsock, not TypedIO.

| Mode | Notification policy | 4 KiB (MiB/s) | 16 KiB (MiB/s) | 64 KiB (MiB/s) |
|---|---|---:|---:|---:|
| 0 | Reserve and commit notify the original shared wait queue | 257.3 | 644.9 | 1,510.4 |
| 1 | Suppress reserve notifications | 321.4 | 709.0 | 2,240.8 |
| 2 | Also separate poll delivery and gate blocking commit wakes on ring demand | 321.1 | 1,155.1 | 3,320.8 |

Mode 2 improved goodput over mode 0 by about 1.25×, 1.79×, and 2.20×. At 4 KiB it did not improve median goodput over mode 1, but the median of the per-run 95th-percentile (p95) round-trip latencies fell from 37.77 to 28.69 µs.

Mode 2 changes poll separation and demand gating together, so this comparison cannot isolate their individual contributions. Copies, service count, carrier parking, and memory protection were unchanged.

Separate 64 KiB diagnostic runs reduced unsuccessful retries from 20,608 to 1 while copied volume stayed constant. The counters count notification calls, not delivered interrupts; measured reserve/copy/commit intervals include preemption and are not a partition of CPU cost. The [retained evidence](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/book/src/design-proposals/2026-11-06-kernelet-vsock.md#validation-and-evidence), including the [benchmark summary](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/prototype/bench/vsock/comparison-summary.txt) and [profiling counters](https://github.com/tatetian/kernelet/blob/6c084ce59c87e3bab00c8e068611ca1d233d8c9e/prototype/bench/vsock/profile-summary.json), supports eliminating needless notifications before changing handles or memory protection.

These results motivate TypedIO’s [notification contract](byte-pipes.md#notifications-and-readiness) and [Vsock waiting policy](vsock.md#data-path-and-waiting-policy). That experiment did not measure TypedIO’s per-pipe locking, poll tracking, or IRQ-callback wakeups.

These results establish a design priority, not an optimal configuration or a TypedIO speedup. The measured `vhost-vsock` reference was faster at 4 KiB, while optimized Kernelet Vsock won at 16 and 64 KiB. Its peer ran outside the VM on a different Linux version; the other peers ran inside. The direct-API diagnostic was only about 1–5% faster than the tenant peer at these sizes and changed both syscall entry and memory access, so it does not identify an isolated syscall cost. The experiment did not exercise TypedIO’s IRQ-callback wakeup path or establish multi-connection scalability.

TypedIO adds per-pipe state, side-effect-free readiness queries, and virtual-IRQ delivery. Its established socket callbacks now wake polling objects directly; control queues use a worker. Neither the old experiment nor a direct-API diagnostic establishes this path’s cost or multi-connection scalability. The separate [TypedIO measurements](performance-results.md) evaluate the implemented path.

## Lessons from TypedIO

**Avoid an interrupt per message.** The first pipe implementation kept data and space interests armed continuously. Each message then interrupted its peer, adding interrupt and wake-up overhead to the small-message copy. One-shot byte-threshold demand now publishes ordinary events only for blocked or polling callers. This confirms the earlier notification experiment’s design priority on the implemented TypedIO path; see [Performance results](performance-results.md).

**Device delivery is not a rescheduling request.** Initially, vOSTD requested preemption after `LINES`. With a single runnable task, the scheduler could switch to idle until the next 1 ms tick. A callback that wakes a task already goes through the scheduler’s preemption decision. [Interrupt delivery](interrupts.md) describes the corrected contract, and [Performance results](performance-results.md) reports the final combined result.

**Spin only while a quick peer response is plausible.** Adaptive retries before sleep raised measured 64-byte round trips from about 75,000 to about 717,000 per second with one vCPU and an extra VM vCPU available for the peer (without pinned physical placement). Bulk throughput changed little. The default 20-microsecond ceiling bounds each retry window, but a slow peer can still waste that much CPU time before sleep; repeated waits can spend more over a whole call. A peer sharing the same CPU cannot run during that spin. This supports an adaptive, disableable policy, not unconditional busy waiting. The [results](performance-results.md) and [waiting policy](vsock.md#data-path-and-waiting-policy) separate the measurement from the implementation.

## Costs and validation

The original hypotheses have different levels of support:

- **Shared stream pipes improve end-to-end Vsock performance.** Confirmed for the reported one-vCPU comparison: TypedIO moves about 6–22 GiB/s across message sizes against about 0.7–3.5 GiB/s for VirtIO Vsock in a standalone Asterinas VM and about 1.1–5.0 GiB/s in a Linux VM, and about 717,000 64-byte round trips per second against 58,000 and 51,000. This is evidence for the whole measured path, including its waiting policy, not an isolated measurement of the removed forwarding copy. See [Performance results](performance-results.md).
- **Inline submission avoids compulsory worker scheduling.** Confirmed by the implementation for eligible Block I/O and by end-to-end execution, but not established as an isolated speedup. Block still pays for wire capture, validation, page retention, vector construction, file submission, and completion. In the [block results](performance-results.md#typedio-block), direct `fio` I/O is 1.05–1.11 times as fast as on standalone Asterinas without an IOMMU and 1.24–1.58 times as fast as with one, while workloads served from the page cache are 8–13% slower on the kernelet. Those tables compare whole systems; separating these costs requires additional instrumentation.
- **Fewer service calls reduce stream overhead.** The contiguous resident user-memory path now uses one `PIPE_COPY` per prefix instead of reserve, repeated tenant-access calls, and commit. This call reduction follows from the code. The [measurements](performance-results.md) show the optimized end-to-end result, but do not isolate a universal cost per saved service call. Vectors, wraparound, and page faults still add work.
- **Independent directions and per-pipe locks scale across connections.** Full-duplex and concurrent-connection tests establish functionality. They do not establish scaling. The [current router locking scheme](vsock.md#data-path-and-waiting-policy) remains a scaling concern; [Performance results](performance-results.md) does not remove the need for a connection/core-count scaling study.
- **Page leases avoid a block payload copy without disproportionate retention cost.** The adapter submits leased pages directly. End-to-end Block measurements exercise that path, but there is no matched copying-adapter comparison or complete retained-memory profile. [Performance results](performance-results.md#typedio-block) therefore supports workload observations, not a general claim about this tradeoff.

The implemented paths have these remaining costs:

| Path | Costs to distinguish |
|---|---|
| Request dispatch | Service entry, wire capture, validation, page retention, backend admission |
| Stream pipes | Two endpoint copies, copy/reservation services, ring wrap, locks, demand, spin, wakeups |
| Inline file I/O | Page vectors, NOWAIT submission, returns, IRQ/BIO completion |
| Worker file I/O | Reserved-work scheduling, blocking file operation, possible asynchronous completion |
| Flush | Earlier writes, worker scheduling, target persistence latency |

The [implementation status](implementation-status.md#measurement-and-acceptance) identifies test targets and their coverage. Native tests validate generated messages, admission rollback, request credits, retained-page lifetime with mocked shims, pipe finalization, demand thresholds, cancellation, endpoint transfer, and backend sequencing. Image and userspace fixtures exercise the Linux and Asterinas integration, including one/two vCPUs, filesystem operations, concurrent connections, partial user faults, and forced sandbox death. Passing those tests is not evidence that every race or failure path below was exercised.

Remaining validation needs to distinguish functional correctness from broader guarantees:

- **Lifetime and accounting.** Stress acceptance against reclaim and teardown, overlapping leases, abandoned handles, and repeated restart. Measure unique retained pages separately from lease references, pipe storage, metadata, and closed queues. Reserved grant address space is not allocated RAM. Native mock tests do not establish Linux memory-controller or worker CPU/I/O attribution.
- **IRQ and readiness races.** Exercise several vCPUs claiming shared lines, publication during drain/rearm, line retirement/reuse, and sustained continuation. Threshold and terminal races have native tests; prolonged multi-source fairness and actual IRQ cost still need targeted measurement. EOF must remain visible after consuming a close event.
- **Connection retirement.** Add a two-sandbox integration fixture, stalled peers, cancellation without subsequent traffic, failed endpoint delivery, and descriptor-installation failure. Native routing tests and the one-sandbox kill fixture cover only part of this space.
- **File adapter failures.** Exercise short I/O, asynchronous NOWAIT retry, callback-before-return, preparation failure, device removal, truncation, and teardown with outstanding I/O. The block layer owns splitting; small underlying byte and segment limits test both worker selection and retry after a NOWAIT attempt. Existing concurrent-write/flush and staging tests do not replace fault injection at each ownership transition.
- **Shared-byte access.** Complete the [access audit](open-questions.md#cross-kernel-byte-access) for guest copies, host copies, scalar/atomic access, and supported Linux targets. A successful workload cannot prove the soundness of overlapping aliases.

Persistence needs a separate oracle. Read-after-write and remount success can come from volatile cache. A controlled loss-of-cache test must distinguish successful preceding writes, earlier write failure, flush failure, and cancellation. The RAM disk establishes functional ordering only; it supplies no power-loss durability.

For reproducible timing, record the exact revision, toolchain, Linux configuration, image, attachment settings, direct/buffered mode, spin settings, and CPU placement. The Vsock benchmark’s fast mode excludes pattern generation and verification after prefaulting buffers. Correctness tests verify bytes separately. Match transfer sizes, volumes, guest CPU counts, and host-peer placement before comparing with VirtIO; native `vhost-vsock` and a host character-device peer are different complete paths.

For Block, match the backing file/device, cache policy, direct/buffered mode, and flush meaning. Identify the actual VirtIO backend and IOMMU configuration. Measure latency through host finalization, image return processing, and BIO completion, rather than stopping at Linux’s callback. A native Linux file workload is a useful control but does not run the same guest filesystem stack.

Keep instrumented diagnostics separate from timing. Further profiles should report latency distributions, CPU time, bytes copied, service calls, notification attempts, delivered IRQs, host wakes, worker runs, unsuccessful retries, and lock contention. Include deferred CPU and memory costs within an explicit accounting scope. Results for one vCPU and a separately running peer do not establish behavior under CPU sharing, many runnable guest tasks, or many connections.

Range-export validation should cover nested pool offsets, partial-page boundaries, and pin/reclaim/teardown races for Direct, Pooled, and Arena storage; the [buffer chapter](kernelet-buffers.md) defines the implemented export contract.
