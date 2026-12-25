# Performance hypotheses and validation

TypedIO replaces device-specific transport machinery with typed transfers and host services. It still pays for service entry, metadata copies, validation, page references, locks, file submission, and notification. Inline handler dispatch removes a compulsory worker hop from eligible requests. Its advantage over a matched VirtIO path remains a hypothesis; this design contains no TypedIO performance result.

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

TypedIO adds per-pipe state, side-effect-free readiness queries, and virtual-IRQ delivery followed by frontend worker processing and task wakeup. These mechanisms need their own measurements. IRQ callbacks execute on a carrier/vCPU; a waiting application task is awakened later by frontend processing. Neither the old experiment nor a direct-API diagnostic establishes this path’s cost or multi-connection scalability.

## Costs and validation

| Path | Costs to isolate |
|---|---|
| Inline request dispatch | One submission service, private wire capture, validation, retention, and backend entry |
| Shared stream pipes | Two application-memory copies, reserve/commit calls, ring wrap, locks, readiness queries, and wakes |
| Direct file I/O | Page-vector construction, file submission, buffer returns, and completion dispatch |
| Worker file I/O | Work admission, scheduling, blocking file operations, and finalization |
| Flush | Waiting for preceding writes, worker dispatch, and target persistence latency |

Use the current checkout as the integration baseline. `linux/version` currently selects Linux 6.16. Record the exact repository commit, host kernel configuration, Rust toolchain, image, attachment parameters, target open flags, and CPU topology with every run. Historical Linux and Asterinas revisions do not establish compatibility with the current BIO, DMA-pool, page-cache, or socket interfaces.

Before timing, audit trusted code against the [open contracts](open-questions.md). A successful workload cannot prove that overlapping host and guest accesses are sound. The initial validation groups are:

- **Messages and admission.** Exercise generated layouts, zeroed inactive fields, invalid enum/boolean/length values, the 4096-byte wire limit, digest mismatches, unsupported resource directions, partial resource acquisition, and rollback. Invalid input must not construct an invalid Rust value, publish a partial acceptance, or access another instance’s memory.
- **Pages and lifetime.** Reject metadata pages, holes, transitional and reclaiming entries, arithmetic overflow, and excessive page counts. Race acceptance with reclaim and teardown, grow the balloon during outstanding I/O, and submit overlapping leases. Remove the grant mapping while a delayed host operation retains pages; host access must use its retained page pointers, and the last lease must permit eventual reclamation without retaining unrelated grant pages.
- **Requests and queues.** Cover inline and late completion, submit-versus-kill, cancellation at every ownership stage, bufferless requests, early BIO drop, abandoned waiters, and buffers returned before or after a general protocol’s reply. Drop queues while slots are occupied and verify autonomous return draining. Test forgotten handles under quotas and prevent callbacks into detached instances.
- **IRQs and readiness.** Cover shared lines, several vCPUs draining the instance-wide bitset, publication during atomic exchange, target fallback, drain/rearm races, capacity-demand registration, interest changes, polling without a binding, and line reuse. Budget exhaustion must schedule continuation. A consumed close event must not hide EOF from a later poller.
- **Pipes and Vsock.** Exercise host-to-guest and guest-to-guest flows, host file operations, listener/backlog limits, receive-credit exhaustion, stale attempts, duplicate control, and detach during handshake. Cover partial user faults, vectored transfers, ring wrap, short peeks, zero-byte cancellation, forgotten reservations, endpoint transfer/drop, reset during copy, poll-only users, signals, and full-duplex operation. Fail endpoint encoding and descriptor installation after the peer has received its roles.
- **Block.** Exercise Direct, Pooled, and Arena storage; nested offsets; partition-sector translation; scattered host pages; partial-page vectors; alignment and byte/vector limits; short file I/O; immediate return and inline callback races; and allocation failure before and after asynchronous ownership begins. Test staging versus flush order, failures and cancellation in each sequencer state, queue closure with I/O outstanding, and current cache-page writeback ownership. Every normal Block completion must follow host quiescence, including error paths.

The file adapter does not construct its own Linux child BIOs, so lower-level splitting is tested through targets that impose small vector and byte limits. If adapter-level splitting or bounce storage is later introduced, add partial-child submission failures, initialized read-copy extents, aggregate status, and copy-back-before-completion tests before treating that path as supported.

Persistence requires a separate oracle. Read-after-write success can come from volatile cache. Use a controlled volatile-cache model to check writes before and after a flush, an earlier failed write, flush failure, and cancellation. Then document which real-device tests actually exercise loss of volatile state. A RAM-disk test establishes functional ordering only, not power-loss durability.

Measure reserved grant address space, currently backed pages, leased pages, page-list metadata, queues awaiting retirement, pipe storage, and adapter allocations separately. `memory_max` reserves address space; it is not a measurement of allocated RAM. Overlapping leases may retain the same page more than once, so report unique physical pages separately from lease-reference counts. Repeated close/reopen and death/restart under quotas must not erase outstanding charges.

Choose a concrete comparison for each device. For Vsock, name the guest frontend, the Linux `vhost-vsock` backend, host socket peer, versions, and enabled features, including any payload zerocopy support. For Block, name the guest VirtIO block frontend and the actual backend, such as QEMU’s block backend or an available in-kernel backend; do not describe them as interchangeable. Match the backing file or device, direct/buffered mode, cache policy, completion meaning, and flush durability. A separate native file-service control with the same target helps isolate common-framework overhead.

For streams, measure small-message echo, sustained streaming, multiple connections, and multiple runnable tasks per vCPU. Sweep pipe capacity, transfer size, batching, and core placement. The initial call budget is two metadata services per guest-side contiguous prefix, plus tenant-copy services where required; count snapshots, interest changes, event drains, and rearming separately. Successful I/O should not generate a new notification solely because an uncontended reservation was released.

For Block, cover sequential and random reads and writes, queue depth, transfer size, fragmented segments, direct and worker execution, and flush/fsync latency. If a copying path is added, compare it explicitly rather than assuming identical payload costs. Report parent-request latency through host finalization, image return processing, and frontend BIO completion, not just the underlying file or BIO callback.

Keep instrumented diagnostics separate from timing runs. Report throughput, latency distributions including slow requests, CPU time, bytes copied, service calls, notification attempts, delivered IRQs, host wakes, worker activations, retries, and lock contention. Include deferred backend CPU and memory charges within a stated accounting scope without adding overlapping VM and endpoint totals. A win in one workload does not establish a general performance ordering.
