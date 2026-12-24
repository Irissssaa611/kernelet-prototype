# vOSTD mm/frame

`meta.rs` reserves the start of the fixed grant for one 64-byte `MetaSlot` per 4 KiB page, including the pages holding the array itself. At boot, vCPU 0 rounds the array up to a page boundary and gives the remaining range to the registered frame allocator. For a 4 MiB grant, 16 of the 1,024 pages hold metadata and 1,008 are available for allocation.

The endovisor links each slot to its Linux `struct page` and stores a reverse link in the descriptor. `meta.rs` uses these links to translate between sandbox addresses and the host physical addresses in tenant page tables.

The [frame allocator](../../../../allocators/grant.rs) uses OSDK's per-vCPU caches, local buddy pools and shared buddy pool. On allocation failure the caller locks all local allocators in vCPU order and tries each one in turn. If none can supply the requested run, it returns their free pages to the shared pool and retries while still holding the local locks.

`allocator.rs` stores the current and peak page counts in one atomic word. A page counts as in use from the time the frame allocator hands it to a caller until the caller returns it. This includes pages held by the Rust heap. Moving free pages between caches and pools leaves both counts unchanged.

The other Rust files link to OSTD's frame implementation. `mod.rs` and `metadata.rs` manage frame references and typed metadata, `segment.rs` handles contiguous runs of sandbox pages, and `alloc_api.rs` defines the allocation interface.
