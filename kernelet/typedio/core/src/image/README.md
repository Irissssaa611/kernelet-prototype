# Image transport

`mod.rs` exports the safe image API and confines the raw host-service call.
`buffer.rs` retains only the untyped frames covering each lent byte range.
`queue.rs` implements discovery, queue ownership, transactional slot rollback,
completion/return processing, and closed-queue retirement.

Submission and queue opening require task context with interrupts enabled and
no spinlocks held. Completion consumption, cancellation, binding, event taking,
rearming, and queue drop are non-sleeping. Queue metadata locks disable local
virtual interrupts; they never span submission. Return owners are extracted under
the lock and dropped outside it. Cancellation preserves encountered completions
in storage reserved at queue open, counted against the same image credit limit.
Transport failures in infallible book APIs panic with the operation name rather
than masquerading as an empty queue.

The registry reserves one entry per opened queue before the host allocates it.
Drop closes and rebinds to a callback-free cleanup line, then marks the entry
closed. vOSTD invokes cleanup on device IRQs and timer ticks. Each pass consumes
at most one completion and sixteen returns per closed queue; timer ticks continue
work when that budget expires. Explicit host retirement precedes local release.
Live queues are never drained by this hook.

`endpoint.rs` implements move-only byte pipe roles, borrowed reservations,
partial-fault VM copies, metadata observers, readiness and IRQ binding. The
combined `PIPE_COPY` path transfers a contiguous user-memory prefix directly
between the tenant address space and retained host storage in one service.
Generic callback views remain available for vectored operations and kernel
buffers. Dropping a forgotten reservation's endpoint unbinds its notification
route; host storage remains retained until instance teardown.
