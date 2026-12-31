# OSTD for the teaching kernels

The teaching kernels depend on this crate as `ostd`. `Cargo.toml` selects the [Kernelet allocators](../../../allocators/README.md) and forwards the scheduler tests' features to vOSTD. `lib.rs` reexports vOSTD and registers the frame allocator, heap allocator and heap slot mapping once per image. Asterinas registers the same allocators in [`aster-core`](../../../../kernel/core/src/vm/mod.rs).
