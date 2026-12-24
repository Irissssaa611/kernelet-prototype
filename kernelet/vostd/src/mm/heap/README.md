# vOSTD heap

The Rust files here link to OSTD's heap implementation. `mod.rs` dispatches Rust allocations to the registered heap allocator. `slab.rs`, `slot.rs` and `slot_list.rs` implement slabs, allocation slots and free lists.

The OSDK heap allocator uses slab caches when both size and alignment are at most 2 KiB. Larger requests and page-aligned objects use whole pages from the same [frame allocator](../frame/README.md). Alignments above 4 KiB are unsupported.
