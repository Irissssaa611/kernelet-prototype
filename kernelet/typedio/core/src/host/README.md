# host

`registry.rs` owns attachments and instance routing; `queue.rs` implements credits, completion and return rings, and IRQ rearm. `buffer.rs` retains page leases. `sync.rs` wraps Linux locks; `sys.rs` declares trusted C shims. See the parent TypedIO README for lock ordering and lifetime rules.

`pipe.rs` provides move-only `Producer`/`Consumer`, RAII reservations, and host-only `PipeControl`. Creation allocates a zeroed, charged ring; subsequent reserve/commit/event operations allocate nothing. `abi.rs` is the complete image service contract (including cancellation, readiness snapshots, event masks, token validity, and error precedence). Endpoint IDs use bit 62 and are not usable before the endpoint-bearing completion is successfully popped. Queue closure resets undelivered endpoints. Host notifiers run under the pipe lock and may only perform bounded, nonblocking wakeup work.
