# TypedIO frontends

`mod.rs` initializes image-side devices before Asterinas publishes block device nodes.
`block.rs` implements the block frontend, retaining BIOs through completion and
serializing submission through a kernel worker. Its IRQ callback only wakes that worker.
The transport and DMA types live in `typedio/core/src/image` and `vostd`.

`selftest.rs` runs transport and vOSTD probes only when the kernel command line
contains the dedicated `typedio-block` fixture command. It checks direction/range
validation, IRQ number lifetime, rejection rollback, bounded credits,
cancellation preserving results, and closed-queue retirement before replacement.
