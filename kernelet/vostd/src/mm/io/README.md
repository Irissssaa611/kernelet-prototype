# vOSTD mm/io

Relative symlinks to OSTD's `mod.rs`, `copy.rs` and `util.rs` provide `VmReader`, `VmWriter`, copy and fill operations, and atomic memory access. The [x86 implementation](../../arch/mm.rs) calls the endovisor to access user memory and passes page faults to the guest handler.
