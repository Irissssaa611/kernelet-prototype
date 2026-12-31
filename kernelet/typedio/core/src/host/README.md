# Host transport

`registry.rs` owns attachments, endpoint registration, and instance routing; `queue.rs` implements credits, completion and return rings, and IRQ rearm. `buffer.rs` retains Linux page leases. `pipe.rs` implements move-only pipe roles, reservations, readiness, and host-only `PipeControl`. `block_target.rs` wraps the trusted Linux file adapter. `sync.rs` wraps Linux locks; `sys.rs` declares the C shims; `mod.rs` exports the API, allocator, and deferred-work support.

[`../abi.rs`](../abi.rs) defines the image service contract. Endpoint IDs are provisional until their reply is successfully popped; closure resets undelivered endpoints. Host notifiers must perform bounded, nonblocking work. See the lock-order documentation beside `Instance` in [`registry.rs`](registry.rs) and the [Vsock router](../../../backends/src/vsock/mod.rs), and the book’s [lifetime rules](../../../../book/src/typedio/lifetime-and-resource-bounds.md).

`regression.rs` asserts that guest copies run outside IRQ-disabling locks and that a concurrent completion survives a failed POP copy. Guest copies, allocation and backend callbacks follow the authoritative `Instance` lock hierarchy in `registry.rs`. Host pipe notifiers also run after metadata unlock. Fixed storage retains each notified role until callback delivery, with no extra allocation or lock; callbacks must not block or reenter a held direction/router mutex.

`regression.rs` asserts that guest copies hold no IRQ-disabling lock, completes another request during a faulted POP, and holds a POP copy open while verifying that CLOSE waits for its transaction.
