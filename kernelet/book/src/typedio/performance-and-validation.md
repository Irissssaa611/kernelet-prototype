# Performance hypotheses and validation

TypedIO avoids device-emulation machinery on the kernelet side, but still pays for service entry, metadata copying, validation, locks, queueing, and wakeups. Reducing those costs is plausible; superiority over a tuned in-kernel VirtIO backend is not established. The [inter-component communication study (PLOS 2021)](https://mars-research.github.io/doc/2021-plos-ipc-overheads.pdf), §§2–3, also motivates measuring register, cache, and abstraction costs rather than counting privilege transitions alone.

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

These results motivate TypedIO’s [notification contract](byte-pipes.md#notifications-and-readiness) and [Vsock waiting policy](vsock.md#data-path-and-waiting-policy). Per-pipe locking, subscriber tracking, and task-level IRQ delivery remain unmeasured extensions of that experiment.

These results establish a design priority, not an optimal configuration or a TypedIO speedup. The measured `vhost-vsock` reference was faster at 4 KiB, while optimized Kernelet Vsock won at 16 and 64 KiB. Its peer ran outside the VM on a different Linux version; the other peers ran inside. The direct-API diagnostic was only about 1–5% faster than the tenant peer at these sizes and changed both syscall entry and memory access, so it does not identify an isolated syscall cost. The experiment did not exercise TypedIO's proposed task-level IRQ path or establish multi-connection scalability.

## Costs and validation

| Path | Potential benefit | Costs and fair baseline |
|---|---|---|
| Shared stream pipes | One payload store shared by endpoints; no forwarding copy | Two application-boundary copies, reservation calls, lock/cache traffic; compare matched virtio-vsock/vhost paths |
| Direct block DMA | Existing BIO storage reaches DMA without an added payload copy | Buffer-retention bookkeeping, one return record for each buffer, possible extra interrupts for returns, and Linux BIO work; VirtIO block can also avoid payload copies |
| Bounced block I/O | Safe compatibility with more targets | Extra copies may erase any transition savings |
| Host scheduling | No separate userspace backend process | In-kernel vhost already avoids that process; endpoint syscalls and worker scheduling remain |
| Batched requests/events | Fewer service calls and wakeups per operation | Latency tradeoffs, queue contention, and readiness bookkeeping |

TypedIO itself has not been executed. Its integration constraints come from source inspection; the preceding measurements concern Kernelet Vsock. The prototype baseline is repository revision `9cb55eccba6a0afe7ec162b286752ccc5ff267c8`, with Linux 6.12 and the Asterinas revision cited above. Existing frame, memory-access, BIO, and socket APIs establish integration constraints; none establishes the soundness or speed of the proposed wrappers.

Implementation validation must audit every unsafe wrapper against its access and lifetime contract, then test the [stated requirements](README.md#design-goals-and-requirements):

| Area | Cases and acceptance criterion |
|---|---|
| Message transfer | Audit nested types, generated wire layouts, padding, digest mismatches between builds, opaque pointers, dependency admission, stale queue/IRQ generations, buffer ranges outside the grant, and resource-transfer rollback. No invalid Rust value or unauthorized access may be constructed. |
| Request lifetime | Exercise submit-versus-kill, inline/late completion, abandoned requests, early BIO drop, partial copy-back, buffers returned before and after their request’s reply, requests and buffers leaked by a backend, and requests and buffers held across kernelet death. No access may reach reclaimed storage; each retired request has one final result and no callback enters a detached instance. |
| Queues and IRQs | Exercise out-of-order completion, shared lines, drain/rearm races, interest installation/removal versus publication or death, polling, and batch waits. Retained work must remain discoverable without a lost wake or unbounded interrupt loop. |
| Vsock and pipes | Exercise concurrent flows, incoming handshakes, delayed controls/address reuse, receive-credit exhaustion, partial/vectored transfers, full-to-available and reservation-release transitions, zero-byte cancellation, poll/epoll-only listeners, interrupted waits, peeking, endpoint drop/transfer, discarded completions, forgotten reservations, and shutdown races. Preserve ordering and partial-I/O behavior; no endpoint may access beyond retained storage. |
| Block integration | Run existing BIO/page-cache callers through pooled buffers, DMA direction/range checks, streaming synchronization, and flush barriers. Preserve completion ownership, writeback snapshots, and persistence ordering. |
| Resource bounds | Exercise saturation, quarantine, and repeated death/restart under per-instance and host-wide quotas. Charges remain until resources can be reclaimed, including whole grants retained by small requests. |

Performance comparisons must match backing devices, payload sizes, queue depths, core placement, polling, and batching across userspace and in-kernel VirtIO baselines. A minimal per-device native service with the same storage, scheduling, and copy policy isolates common-framework overhead. Compare types that are their own wire form with types that need conversion; measure throughput, tail latency (delays among the slowest operations), CPU time, payload copies, service/notification counts, and retained memory.

Keep instrumented diagnostics separate from timing runs; count reservation/commit service calls, eligible and suppressed notifications, IRQ deliveries, worker activations, unsuccessful retries, and lock contention. Use benchmark-only controls to compare reserve-and-commit notifications, commit-only notifications, and independent poll/demand gating within TypedIO, holding storage, locking, and task scheduling fixed. Then isolate subscriber tracking, task-level waits, and batching.

Cover small-message echo, sustained streaming, multiple connections, and several runnable tasks per vCPU; sweep pipe capacity and verify notification savings do not merely move work into polling or worsen tail latency.

Include asynchronous backend CPU within a stated accounting scope without adding overlapping endpoint and VM totals. A win in one configuration does not establish a general ordering.
