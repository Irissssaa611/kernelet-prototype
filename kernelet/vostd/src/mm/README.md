# vOSTD mm

The endovisor reserves a contiguous kernel virtual address range and changes which pages have backing as the sandbox runs. In `mod.rs`, a sandbox physical address (`Paddr`) is the virtual address of the same byte in that range. The [frame allocator](frame/README.md) and [Rust heap](heap/README.md) share the grant. Consecutive sandbox pages can have unrelated host physical addresses (`HostPaddr`).

`backend.rs` asks Linux to allocate missing page tables, switch address spaces and reclaim empty tables. `page_table.rs` reads and updates leaf entries for 4 KiB pages through Linux's direct map. [`io/`](io/README.md) shares OSTD's implementation and accesses the current task's user virtual addresses directly. When `vm_space.rs` needs the frame behind a mapping, it follows the Linux page descriptor's link back to the frame metadata. It releases the mapping's reference after a synchronous TLB flush.

`dma.rs` implements OSTD-shaped streaming and coherent DMA storage over retained
untyped grant segments. Device addresses are sandbox grant addresses, not Linux
physical addresses. Synchronization validates bounds and direction; no cache,
IOMMU or bounce operation is needed for the coherent host-access profile.
