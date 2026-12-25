# vOSTD mm

The endovisor reserves a contiguous kernel virtual address range and changes which pages have backing as the sandbox runs. In `mod.rs`, a sandbox physical address (`Paddr`) is the virtual address of the same byte in that range. The [frame allocator](frame/README.md) and [Rust heap](heap/README.md) share the grant. Consecutive sandbox pages can have unrelated host physical addresses (`HostPaddr`).

`backend.rs` passes the host physical address and grant index of a frame to `vm_map`. The endovisor checks them and updates the tenant's Linux page table. `page_table.rs` walks the table through Linux's direct map. For tenant copies, `io.rs` uses the direct-map alias of each mapped page. When `vm_space.rs` needs the frame behind a mapping, it follows the Linux page descriptor's link back to the frame metadata.
