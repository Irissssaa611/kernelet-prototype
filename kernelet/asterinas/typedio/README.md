# TypedIO frontends

`mod.rs` initializes image-side devices before Asterinas publishes block device nodes.
`block.rs` implements the block frontend, retaining BIOs through completion and
submitting inline when the caller can sleep and no earlier BIO is staged.
A reservation under an IRQ-safe state lock preserves admission order across the
host call without holding a spinlock. Atomic-context callers and contenders stage
their BIOs for a kernel worker. Its IRQ callback drains a bounded completion batch,
completes BIOs through the block softirq, and rearms or raises a continuation.
The worker is only notified when there is staged work.
The transport and DMA types live in `typedio/core/src/image` and `vostd`.

`selftest.rs` runs transport and vOSTD probes only when the kernel command line
contains the dedicated `typedio-block` fixture command. It checks direction/range
validation, IRQ number lifetime, rejection rollback, bounded credits,
cancellation preserving results, and closed-queue retirement before replacement.
Frontend probes also stage a batch larger than the tag table under preemption and
IRQ guards, then flush and verify every page without first waiting for the writes.
