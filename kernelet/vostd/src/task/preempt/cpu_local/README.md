# Virtual interrupt state

`irq.rs` provides the x86-64 operations on the running vCPU's interrupt word.
Only the parent guard implementation can update the mask and nesting count through these operations.
