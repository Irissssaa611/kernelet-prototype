# vOSTD mm/io

Relative symlinks to OSTD's `mod.rs`, `copy.rs` and `util.rs` provide `VmReader`, `VmWriter`, copy and fill operations, and atomic memory access.
The [x86 implementation](../../arch/mm.rs) applies the host's SMAP policy to scalar short accesses and OSTD's fallible routines.
[Trap handling](../../arch/trap.rs) passes supervisor faults on tenant addresses to OSTD.
