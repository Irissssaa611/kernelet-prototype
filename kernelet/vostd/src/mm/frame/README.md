# vOSTD mm/frame

`meta.rs` reserves the start of the grant for one 64-byte `MetaSlot` per 4 KiB of maximum capacity, including the pages holding the array itself. At boot, vCPU 0 rounds the array up to a page boundary and gives only backed data pages to the registered frame allocator. When `memory_initial` and `memory_max` are both 4 MiB, 16 of the 1,024 pages hold metadata and the allocator receives 1,008 data pages at boot.

The endovisor links each backed slot to its Linux `struct page` and stores a reverse link in the descriptor. `meta.rs` uses these links to translate between sandbox addresses and the host physical addresses in tenant page tables.

The [frame allocator](../../../../allocators/grant.rs) uses OSDK's per-vCPU caches, local buddy pools and shared buddy pool. On allocation failure the caller locks all local allocators in vCPU order and tries each one in turn. If none can supply the requested run, it returns their free pages to the shared pool and retries while still holding the local locks.

`allocator.rs` folds per-vCPU usage deltas into atomic current and peak page counts. A page counts as in use from the time the frame allocator hands it to a caller until the caller returns it. This includes pages held by the Rust heap. Moving free pages between caches and pools leaves both counts unchanged.

The [balloon](allocator/README.md) transfers pages between Linux and the buddy pools. Only backed pages can enter the pools.

The other Rust files link to OSTD's frame implementation. `mod.rs` and `metadata.rs` manage frame references and typed metadata, `segment.rs` handles contiguous runs of sandbox pages, and `alloc_api.rs` defines the allocation interface.
