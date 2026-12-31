# vOSTD arch/cpu

The architecture layer defines the x86-64 CPU context in `context.rs` for transitions to user mode.
`fpu.rs` manages tenant floating-point state using the carrier layout supplied at boot.
The `cpuid.rs` link shares CPU queries with OSTD.
