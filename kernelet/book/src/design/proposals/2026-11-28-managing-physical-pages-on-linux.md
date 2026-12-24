# 2026-11-28 Physical memory management in Kernelet

<a id="2026-11-28-managing-physical-pages-on-linux"></a>
<a id="2026-11-28-reusing-linux-page-descriptors-for-vostd-metadata"></a>

- Status: Draft
- Author(s): Plucky923
- Discussion: How can Asterinas allocate and recycle memory within a sandbox's grant and resume on a different set of Linux pages?
- Affected chapters: [The grant and the direct map](../the-kernelet-abi.md#the-grant-and-the-direct-map), [Tenant memory on Linux's page tables](../tenant-memory-on-linux-page-tables.md), [What vOSTD adds on top](../what-vostd-adds-on-top.md), and [Stopping a kernelet](../stopping-a-kernelet.md).
- Implementation or experiments: Proposed. The [current endovisor](../the-endovisor-uapi.md#klet_get_stats) supplies a fixed grant.

## Summary

We propose to give Asterinas a [contiguous physical address space](#setting-up-sandbox-physical-memory) of a fixed size. Linux can supply host pages at startup or [on demand](#cooperative-physical-memory-management). Asterinas manages the free memory, heap and frame references within that space. Linux can supply different pages on [restore](#checkpoint-and-restore) without changing the addresses Asterinas uses.

vOSTD keeps one 64-byte `MetaSlot` per sandbox page. A new `page` field in each slot points to the Linux descriptor of the current host page or holds `NULL` when the sandbox page has no backing.

## Problem and motivation

We want Asterinas to manage the [physical memory Linux grants each sandbox](../the-kernelet-abi.md#the-grant-and-the-direct-map) with its own frame and heap allocators. This raises three challenges.

**Physical contiguity.** Asterinas's [buddy allocator](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/set.rs#L59-L85) and [`Segment`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/segment.rs#L13-L35) rely on consecutive physical addresses. If Linux supplies scattered pages, a multi-page allocation can fail even when enough memory is free.

**Address stability.** Asterinas [caches physical addresses](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/cache.rs#L13-L31) and keeps pointers to frame metadata and heap objects. After [checkpoint and restore](#checkpoint-and-restore), these addresses and pointers must still identify the same allocations even if Linux supplies different physical pages.

**Dynamic memory allocation.** A sandbox's memory demand varies over time. Allocating enough memory at startup for peak demand leaves pages idle when demand falls. A running sandbox should be able to request more pages from Linux and return unused pages without disturbing live allocations.

## Proposed change

At sandbox creation, the endovisor reserves a contiguous range of host kernel virtual addresses. vOSTD uses this range as the sandbox's physical address space. Each sandbox physical address (`Paddr`) is numerically equal to its corresponding host kernel virtual address (`Vaddr`).

The reserved range determines the sandbox's maximum physical memory size. At vOSTD's request, the endovisor maps Linux physical pages into this range or unmaps and releases them. The underlying physical pages can be scattered, and the amount of memory allocated by Linux can grow or shrink while the sandbox runs.

<figure class="diagram" id="grant-layout">

[![Pages 0–7 hold 512 MetaSlot entries. Frame.ptr points to meta[8]. The page field points to vmemmap[700], whose back_ptr points back to meta[8]. Host page 700 backs sandbox page 8 at base + 32 KiB.](../../images/sandbox-memory-layout.png)](../../images/sandbox-memory-layout.png)

<figcaption>To map sandbox page 8, vOSTD follows <code>meta[8].page</code> to <code>vmemmap[700]</code>. Given host page number 700 from a PTE, it follows <code>vmemmap[700].back_ptr</code> to <code>meta[8]</code>.</figcaption>
</figure>

### Setting up sandbox physical memory

Throughout the Asterinas kernel, `Paddr` denotes a sandbox physical address. To access a mapped sandbox page, the kernel uses the same numerical value as a host kernel virtual address. We use `HostPaddr` for the host physical address that vOSTD needs when [building a hardware page-table entry](#translating-addresses-for-hardware-mappings).

In the figure above, sandbox pages 8 and 9 have consecutive `Paddr` values, `base + 32 KiB` and `base + 36 KiB`. Asterinas can manage them as a single [`Segment`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/segment.rs#L13-L35). The CPU translates loads and stores through the host kernel page tables to host pages 700 and 1200, respectively.

This proposal covers ordinary 4 KiB pages on native Linux v6.12 x86-64. It does not guarantee host physical contiguity for DMA or huge mappings.

Like native OSTD, vOSTD maintains an array of `MetaSlot` entries, one for each sandbox physical page. At startup, the endovisor maps the array and initializes each slot's `page` pointer. vOSTD initializes the remaining fields and gives the buddy allocator only free pages that already have host backing.

In the [2 MiB example](#proposed-change), the 512 entries occupy the first eight pages (32 KiB) at 64 bytes per entry. The endovisor keeps these eight pages mapped and supplies host pages for the remaining 504 sandbox pages [on demand](#cooperative-physical-memory-management).

For ordinary kernel loads and stores, the CPU translates `Paddr` through the host kernel page tables. When [constructing a user PTE](#translating-addresses-for-hardware-mappings), vOSTD must obtain the frame's `HostPaddr` explicitly.

To avoid walking the host kernel page tables for each mapping, we extend [OSTD's `MetaSlot`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L75-L122) with a pointer to Linux's `struct page`. With [`CONFIG_SPARSEMEM_VMEMMAP=y`](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/memory_model.h#L34-L38), vOSTD can derive `HostPaddr` in constant time from the descriptor's position in `vmemmap`. A `NULL` pointer means that no host page currently backs this sandbox page.

Reducing `ref_count` and `in_list` from 64 to 32 bits each frees 8 bytes for the pointer while keeping `MetaSlot` at 64 bytes.

*Proposed vOSTD layout on x86-64, with byte offsets from the start of the slot.*

```rust
#[repr(C)]
struct MetaSlot {
    storage: UnsafeCell<[u8; 40]>,                          // +0
    ref_count: AtomicU32,                                   // +40
    in_list: AtomicU32,                                     // +44
    vtable_ptr: UnsafeCell<MaybeUninit<FrameMetaVtablePtr>>, // +48
    page: UnsafeCell<*const LinuxPage>,                     // +56
}
```

As in native OSTD, [`Frame.ptr`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L82-L94) points to the frame's `MetaSlot`. In the [figure above](#proposed-change), `Frame.ptr` points to `meta[8]`, whose `page` field points to `vmemmap[700]`.

Under the proposed Kernelet ABI, the array starts at `base`. The endovisor sees each slot as a 64-byte `struct klet_meta_slot` with `page` at offset 56. The other 56 bytes are private to vOSTD.

### Translating addresses for hardware mappings

**Creating a mapping.** When the [Asterinas fault handler](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/vm/vmar/vm_mapping.rs#L538-L569) calls `cursor.map(frame, map_prop)`, vOSTD follows `MetaSlot.page` to the Linux page descriptor. Its [index in `vmemmap`](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/memory_model.h#L34-L38) is the host page frame number (PFN). In the [example above](#proposed-change), `meta[8].page` points to `vmemmap[700]`, so the resulting PTE maps host page 700.

At sandbox creation, the endovisor supplies vOSTD with the base address of `vmemmap` (`vmemmap_base`) and the size of each `struct page` in bytes (`sizeof_struct_page`).

*Proposed vOSTD pseudocode for a live frame whose backing is stable.*

```rust
let page = frame.slot().page();
let pfn = (page.addr() - vmemmap_base) / sizeof_struct_page;
let host_paddr = pfn * PAGE_SIZE;

let pte = make_pte(host_paddr, map_prop);
```

**Finding a frame's metadata from a PTE.** When [`unmap()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/vm_space.rs#L475-L505) removes a mapping, vOSTD needs the frame's `MetaSlot` to decrement its reference count. [Native OSTD](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L25-L30) uses the PFN in the PTE as the slot index.

In the [figure above](#proposed-change), the PTE holds host PFN 700, but the reference count is in `meta[8]`. Linux can back sandbox page 8 with any host page, so vOSTD cannot derive 8 from 700.

On x86-64, Linux lets the page owner reuse [five 8-byte words in `struct page`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L42-L49), with bit 0 of the first word reserved. For each sandbox data page, Kernelet keeps `page->mapping` set to `NULL`, leaving **four words (32 bytes)** for its own use.

The endovisor uses one of these 8-byte words, the [`index` field](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L103-L108), to store `back_ptr`. When [assigning host page 700 to sandbox page 8](#managing-kernel-mappings), it sets `vmemmap[700].back_ptr` to `&meta[8]`.

*Proposed lookup for a tracked frame while its host page remains assigned.*

```rust
let page = pfn_to_page(pte.pfn()); // &vmemmap[700]
let slot = page.back_ptr();        // &meta[8]
```

Before using the slot, vOSTD checks that `back_ptr` points to an entry in this sandbox's `MetaSlot` array and that the entry's `page` field points back to the same Linux descriptor.

### Cooperative physical memory management

**Motivation.** A sandbox's memory demand varies throughout its lifetime. We want Linux to allocate physical pages as the sandbox's demand grows and reclaim them as demand falls. However, when Asterinas frees a page, it returns the page to its own buddy allocator. Linux still considers the page allocated to the sandbox. Kernelet therefore needs a mechanism to transfer physical pages between the two allocators.

**Demand paging.** Linux could allocate a host page when the kernel first reads or writes an unbacked sandbox page and triggers a page fault. But [`cursor.map()`](#translating-addresses-for-hardware-mappings) needs the host PFN to build a user PTE, even if the kernel has never accessed the page's contents.

**Our approach.** We co-design vOSTD and the endovisor to adjust the sandbox's memory use without relying on kernel-mode page faults. As Asterinas allocates and frees frames, vOSTD tracks how many free pages remain in the buddy allocator. When free pages run low, vOSTD asks the endovisor to allocate and map more host pages. When there is a surplus, vOSTD takes pages out of the buddy allocator and asks the endovisor to return their backing pages to Linux.

#### Overview

We propose to implement a **memory balloon** inside vOSTD. At startup, Linux supplies only the host pages needed to initialize the sandbox. vOSTD gives the buddy allocator only free pages that already have host backing. The balloon holds the remaining unbacked pages, keeping them out of the buddy allocator.

This ensures that every frame the buddy allocator returns already has a host page mapped at its sandbox address.

The balloon adjusts the amount of physical memory available to Asterinas through two operations.

- **Deflation (growing memory).** The balloon requests host pages from the endovisor. Once the endovisor maps them into the sandbox's address space, the balloon releases the corresponding sandbox pages to the buddy allocator.
- **Inflation (shrinking memory).** The balloon takes free pages from the buddy allocator and asks the endovisor to unmap and return their backing pages to Linux. The balloon retains the corresponding sandbox pages until Asterinas needs more memory.

<figure class="diagram" id="balloon-architecture">

[![vOSTD calls the FrameAllocator registered by Asterinas for ordinary frame requests. The balloon uses the free page count to decide when to request or release host pages through the endovisor.](../../images/balloon-architecture.png)](../../images/balloon-architecture.png)

<figcaption>Ordinary frame allocations and deallocations take place entirely within the kernelet. Only when <a href="#automatic-balloon-resizing">resizing the balloon</a> does vOSTD <a href="#interaction-with-linux">interact with the endovisor</a> to acquire or release host physical pages.</figcaption>
</figure>

#### Balloon data structure

The balloon can access a sandbox page's metadata even when the page has no host backing. The [`MetaSlot` array](#setting-up-sandbox-physical-memory) stays mapped throughout the sandbox's lifetime.

Like Asterinas's [buddy allocator](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/chunk.rs#L110-L130), the balloon groups consecutive sandbox pages into blocks and maintains a linked list of these blocks. It stores each block's list node, `Link<BalloonMeta>`, in the first page's `MetaSlot`. A 2 MiB block containing 512 pages therefore requires only one list node.

*Proposed vOSTD metadata for one block.*

```rust
struct BalloonMeta {
    /// Number of consecutive sandbox pages in this block.
    nr_pages: usize,

    /// Whether the balloon acquired this block from the buddy allocator.
    from_allocator: bool,
}

impl_frame_meta_for!(BalloonMeta);
```

**Why record the block's origin?** Once the endovisor maps the pages, `from_allocator` tells vOSTD which [`GlobalFrameAllocator` method](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L156-L175) to call.

- If the balloon has held the pages **since startup** (`false`), vOSTD calls `add_free_memory()` to add them to the buddy allocator for the first time.
- If the balloon acquired the pages through `alloc()` **during inflation** (`true`), vOSTD returns them with `dealloc()`. The allocator forbids adding the same pages twice.

**Tracking available blocks.** Each `BalloonMeta` describes one block. In the proposed vOSTD design, `BalloonBlocks` links all the blocks available for deflation.

```rust
struct BalloonBlocks {
    /// One list node per block.
    blocks: LinkedList<BalloonMeta>,

    /// Total number of pages in the list.
    nr_pages: usize,
}
```

For example, suppose the balloon holds two blocks.

| Sandbox pages | List node | `BalloonMeta.nr_pages` |
| --- | --- | ---: |
| 100–199 | `meta[100]` | 100 |
| 300–319 | `meta[300]` | 20 |

The list has two nodes. `BalloonBlocks.nr_pages` stores the total of 120 pages, so vOSTD can check how many pages are available without traversing the list.

**Pages under reclaim stay off the list.** A vCPU can take any listed block for deflation. To prevent it from reusing an address while Linux is still unmapping it, vOSTD keeps those ranges in a [shared reclaim request](#interaction-with-linux) until Linux finishes.

Each sandbox has one request. vOSTD and the endovisor share a single atomic byte, `ReclaimRequest.state`, to coordinate its use.

*Proposed vOSTD balloon and reclaim request states.*

```rust
struct Balloon {
    /// Prevents multiple vCPUs from acting on the same watermark at once.
    resizing: AtomicBool,

    /// Protects the list and its page count.
    available: SpinLock<BalloonBlocks, LocalIrqDisabled>,

    /// Tracks one asynchronous reclaim request shared with the endovisor.
    reclaim: &'static ReclaimRequest,
}

#[repr(u8)]
enum ReclaimState {
    Empty = 0, // A vCPU can claim the request.
    Busy  = 1, // A vCPU is preparing the batch or Linux is reclaiming it.
    Done  = 2, // Linux has released the host pages.
}
```

| Transition | Who changes the state and when |
| --- | --- |
| `Empty → Busy` | A vCPU claims the request with `compare_exchange()` before taking pages from the buddy allocator. |
| `Busy → Done` | The Linux worker releases the last host page in the batch and signals completion. |
| `Done → Empty` | The first `inflate()` or `deflate()` call to observe `Done` adds the ranges to the balloon list and resets the request under the balloon lock. |
| `Busy → Empty` | If the batch is empty or submission fails, the caller resets the request after returning any pages it took. |

**Why keep `resizing` separate?** `resizing` prevents two vCPUs from responding to the same [watermark](#automatic-balloon-resizing) at once. `ReclaimRequest.state` tracks only the reclaim request. As soon as a vCPU submits the request, it clears `resizing`. While the request is `Busy`, another vCPU skips inflation but can still deflate the balloon using available blocks.

vOSTD releases the list lock before calling the buddy allocator or the endovisor.

#### Page ownership

**Why mark every page in a balloon block?** Suppose the balloon holds pages 100–199. Its [linked list](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L31-L34) holds a `UniqueFrame` only for page 100. If page 150 still carried `REF_COUNT_UNUSED`, [`Frame::from_unused()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L114-L126) could claim it by address without consulting the buddy allocator. The first access to the frame's data would trigger a kernel-mode page fault because page 150 has no host backing.

vOSTD therefore marks pages 101–199 with `REF_COUNT_BALLOON` to prevent callers from acquiring them as frames.

| Page | `MetaSlot.ref_count` |
| --- | --- |
| 100 | `REF_COUNT_UNIQUE` |
| 101–199 | `REF_COUNT_BALLOON` |

**Changes to frame acquisition.** `Frame::from_unused()` calls [`MetaSlot::get_from_unused()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L233-L248), which already accepts only `REF_COUNT_UNUSED`. [`Frame::from_in_use()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L135-L146) calls [`MetaSlot::get_from_in_use()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L267-L300). We extend this method to reject `REF_COUNT_BALLOON` before treating the value as a reference count.

*Proposed vOSTD pseudocode for the state check in `MetaSlot::get_from_in_use()`.*

```rust
match slot.ref_count.load(Relaxed) {
    REF_COUNT_BALLOON => return Err(Busy), // New
    REF_COUNT_UNUSED => return Err(Unused),
    REF_COUNT_UNIQUE => return Err(Unique),
    0 => return Err(Busy),
    count => try_increment(count),
}
```

**Protecting pages during inflation.** Suppose vOSTD takes pages 180–199 from the buddy allocator. Another caller could still claim page 185 by address through `Frame::from_unused()`. Before calling [`mem_reclaim()`](#interaction-with-linux), vOSTD atomically changes each page's `ref_count` from `REF_COUNT_UNUSED` to `REF_COUNT_BALLOON`. If any claim fails, vOSTD undoes its own claims and submits no request.

All 20 pages keep this marking while Linux unmaps and releases their host pages. Once vOSTD observes `Done`, it adds the range to the balloon list. If the range forms a separate block, only page 180 becomes a list node.

| Page | During reclaim | After joining the list as a separate block |
| --- | --- | --- |
| 180 | `REF_COUNT_BALLOON` | `REF_COUNT_UNIQUE` |
| 181–199 | `REF_COUNT_BALLOON` | `REF_COUNT_BALLOON` |

#### Splitting and merging balloon blocks

**Taking pages for deflation.** When the balloon needs only part of a block, it takes pages from the end so the list node in the first page stays in place.

Suppose the first block covers pages 100–199 and vOSTD needs 20 pages. It takes pages 180–199 and reduces `nr_pages` from 100 to 80. Page 179 becomes the new tail, so vOSTD stores the address of page 100 in `meta[179]`. If vOSTD takes the whole block, it removes the list node.

<figure class="diagram" id="balloon-deflation">

[![The block's head stays at page 100 as its tail moves from page 199 to 179. The endovisor maps host pages for sandbox pages 180–199.](../../images/balloon-blocks.png)](../../images/balloon-blocks.png)

<figcaption>Taking pages 180–199 from the balloon reserves their addresses. vOSTD gives them to the buddy allocator only after <code>mem_assign()</code> maps them.</figcaption>
</figure>

**Deflating the balloon.** To make more memory available to the buddy allocator, vOSTD performs three steps.

1. **Reserve sandbox addresses.** Under the balloon lock, vOSTD takes a range of pages from the balloon and records its [`from_allocator` flag](#balloon-data-structure).
2. **Allocate host pages.** vOSTD releases the lock and calls [`mem_assign()`](#interaction-with-linux). The endovisor allocates host pages, maps them at the reserved addresses and sets [both metadata pointers](#translating-addresses-for-hardware-mappings).
3. **Hand mapped pages to the buddy allocator.** vOSTD calls `add_free_memory()` for pages held since startup or `dealloc()` for pages previously taken from the allocator. It returns any unmapped pages to the balloon.

Each vCPU reserves a disjoint range before releasing the lock, so multiple vCPUs can call `mem_assign()` concurrently.

*Proposed vOSTD pseudocode for step 1. The caller holds the balloon lock.*

```rust
// Takes up to `want` pages for deflation.
fn take(want: usize) -> Pages {
    let block = list.first();
    if block.nr_pages <= want {
        // Take the whole block.
        list.remove(block);
        return block.pages();
    }
    // Take the last `want` pages. The list node in the first page stays put.
    let taken = block.last_pages(want);
    block.shrink_by(want);
    taken
}
```

**Merging adjacent blocks.** vOSTD adds pages to the balloon list when `mem_assign()` leaves them unmapped or when Linux completes a reclaim request.

Suppose vOSTD requests pages 180–199 and [`mem_assign()`](#interaction-with-linux) maps only pages 190–199. vOSTD gives those ten pages to the buddy allocator and returns pages 180–189 to the balloon. If pages 100–179 are still on the list and have the same [`from_allocator` flag](#balloon-data-structure), vOSTD merges the two ranges into one block covering pages 100–189.

Merging reduces fragmentation so the balloon can supply larger contiguous ranges of sandbox addresses on the next deflation.

**Finding adjacent blocks.** When pages 180–189 return to the balloon, vOSTD can check page 190 directly for a list node. On the other side, page 179 is the last page of the preceding block. Its list node is on page 100.

For each multi-page block, vOSTD stores the first page's sandbox address in the last page's `MetaSlot`. In this example, `meta[179]` gives vOSTD the address of page 100 in constant time, without a list traversal.

*Proposed vOSTD layout for the last page of a multi-page block.*

```rust
struct BalloonTailMeta {
    /// Sandbox address of the first page in this block.
    head: Paddr,
}
```

A single-page block needs only its list node.

**When can two blocks merge?** vOSTD checks two conditions under the balloon lock.

- **The neighbor is still on the list and adjacent.** Suppose another vCPU takes pages 160–179. The old tail record may still point to page 100, and [`list.contains()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L146-L151) still finds that node. Its current `nr_pages` is 60, so the block ends at page 159. Merging it with pages 180–189 would include pages 160–179, which the other vCPU owns.
- **Both blocks have the same origin.** A merged block has one [`from_allocator` flag](#balloon-data-structure). It determines whether vOSTD calls `add_free_memory()` or `dealloc()` for the entire block.

*Proposed vOSTD pseudocode. The caller holds the balloon lock. `end` is the address just past a range.*

```rust
fn listed_block(head: Paddr) -> Option<Block> {
    if !list.contains(head) {
        return None;
    }
    Some(list.block_at(head))
}

fn insert(mut pages: Pages) {
    // The preceding page may be a list node or hold a readable tail record.
    // Check the candidate's current length before merging.
    if let Some(prev) = candidate_before(pages.start).and_then(listed_block)
        && prev.start + prev.nr_pages * PAGE_SIZE == pages.start
        && prev.from_allocator == pages.from_allocator
    {
        pages.start = prev.start;
        list.remove(prev);
    }

    // The following block must start exactly at pages.end.
    if let Some(next) = listed_block(pages.end)
        && next.from_allocator == pages.from_allocator
    {
        pages.end = next.start + next.nr_pages * PAGE_SIZE;
        list.remove(next);
    }

    // Record the new head and, for a multi-page block, the new tail.
    list.push(pages);
}
```

#### Interaction with Linux

vOSTD uses two proposed [endovisor services](../the-kernelet-abi.md#the-three-tables) to resize the sandbox.

- **`mem_assign()`** synchronously allocates host pages and maps them at the requested sandbox addresses.
- **`mem_reclaim()`** asks Linux to unmap the specified sandbox pages and release their backing host pages asynchronously.

Both services can process several disjoint address ranges in one request, so vOSTD enters Linux only once per batch. Concurrent requests must also cover disjoint sandbox addresses.

**Address ranges.** Both services use `MemoryRange` to describe consecutive sandbox pages. For example, a request for pages 100–199 and 300–319 needs two entries, one for 100 pages and one for 20.

```rust
#[repr(C)]
struct MemoryRange {
    /// Sandbox physical address of the first page.
    start: Paddr,
    /// Number of consecutive 4 KiB pages.
    nr_pages: usize,
}
```

**`mem_assign()`** borrows the caller's ranges only until it returns. `Ok(n)` reports how many pages the endovisor mapped, which may be fewer than requested. `Err` means it mapped none.

```rust
fn mem_assign(ranges: &[MemoryRange]) -> Result<usize>;
```

**`mem_reclaim()`** takes no arguments because the endovisor already knows the address of the sandbox's shared [`ReclaimRequest`](#balloon-data-structure). Only the vCPU that claims the request writes `nr_ranges` and `ranges` before calling `mem_reclaim()`. The call returns `Ok(())` if Linux accepts the batch. The shared request remains accessible after the call returns, so vOSTD can check for completion when the Linux worker sets `state` to `Done`.

```rust
fn mem_reclaim() -> Result<()>;

#[repr(C)]
struct ReclaimRequest {
    /// Shared ReclaimState, initially Empty.
    state: AtomicU8,
    /// Number of valid entries in ranges.
    nr_ranges: SyncUnsafeCell<usize>,
    /// Sandbox address ranges submitted for reclaim.
    ranges: SyncUnsafeCell<[MemoryRange; RECLAIM_MAX_RANGES]>,
}
```

**Deflation is synchronous.** The buddy allocator can use a page as soon as it receives it. For each page it reports as ready, `mem_assign()` must first establish the mapping and set [both metadata pointers](#translating-addresses-for-hardware-mappings). Installing a mapping in an empty PTE requires no TLB invalidation on other CPUs.

**Handling partial allocation.** `mem_assign()` processes ranges in array order and stops at the first failure. Within each range, it maps pages **from high to low sandbox addresses**. This keeps any unmapped pages next to the rest of the [original balloon block](#splitting-and-merging-balloon-blocks).

Suppose vOSTD takes pages 180–199 from the block covering pages 100–199. If Linux runs out of memory after mapping ten pages, `mem_assign()` returns `Ok(10)`. vOSTD gives pages 190–199 to the buddy allocator and returns pages 180–189 to the balloon. If pages 100–179 are still available, the balloon can merge the two ranges into a single block covering pages 100–189.

<details>
<summary>How vOSTD divides a partly mapped batch</summary>

*Proposed vOSTD pseudocode. Each caller keeps its own fixed-size batch and the origin of each range.*

```rust
fn deflate(want: usize) {
    // Reserve disjoint blocks before releasing the lock.
    let batch = {
        let mut b = balloon.available.lock();
        collect_completed_request(&mut b);
        b.take_batch(want) // Repeatedly call take() while blocks are available.
    };
    if batch.is_empty() {
        return;
    }

    let n = mem_assign(batch.ranges()).unwrap_or(0);
    let (mapped, unmapped) = batch.split_in_mapping_order(n);

    // Restore REF_COUNT_UNUSED and use each range's saved origin.
    hand_to_buddy(mapped);
    let mut b = balloon.available.lock();
    for range in unmapped {
        b.insert(range);
    }
}
```

</details>

**Why asynchronous inflation?** On Linux v6.12 x86-64, [`flush_tlb_kernel_range()`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L1060-L1078) [requires local interrupts to be enabled on entry](https://github.com/torvalds/linux/blob/v6.12/kernel/smp.c#L1030-L1043) and [spins while waiting for other CPUs](https://github.com/torvalds/linux/blob/v6.12/kernel/smp.c#L879-L886). The caller may have interrupts disabled, so `mem_reclaim()` queues the request and returns, leaving a [Linux worker](#managing-kernel-mappings) to wait for the flush before releasing the host pages.

If `mem_reclaim()` succeeds, the submitting vCPU leaves `state` unchanged because the Linux worker may already have set it to `Done`. On failure, Linux has queued no work. vOSTD returns the pages to the buddy allocator and then resets `state` to `Empty`.

**When do pages rejoin the balloon list?** For sandbox pages 180–199, the Linux worker removes the mappings, flushes the TLB and releases the host pages. It then sets `ReclaimRequest.state` to `Done`. The sandbox addresses remain in the request.

Both `inflate()` and `deflate()` start by calling `collect_completed_request()` under the balloon lock. The first vCPU to observe `Done` adds pages 180–199 to the list and resets the request to `Empty`. Since Linux has already freed the host pages, vOSTD can wait until the next resize to collect the ranges without a callback or a dedicated task.

| Stage | Host page | Where vOSTD tracks the sandbox page |
| --- | --- | --- |
| Before inflation | Mapped | In use by Asterinas or free in the buddy allocator |
| Reclaim in progress (`Busy`) | Linux may still be removing the mapping | Reclaim request |
| Reclaim complete (`Done`) | Released | Reclaim request |
| After collection | None | Balloon list, available for deflation |

<figure class="diagram" id="balloon-inflation">

[![vOSTD claims the request by changing Empty to Busy and submits pages 180–199. The Linux worker unmaps the pages, flushes the TLB, releases the host pages and sets Done. vOSTD adds the pages to the balloon list and resets the state to Empty.](../../images/balloon-reclaim.png)](../../images/balloon-reclaim.png)

<figcaption>The submitting vCPU can continue as soon as <code>mem_reclaim()</code> returns. Any vCPU can collect the completed request on the next resize.</figcaption>
</figure>

*Proposed vOSTD pseudocode. `request` refers to `balloon.reclaim`. The state names denote their [`u8` values](#balloon-data-structure).*

```rust
fn inflate(want: usize) {
    {
        let mut b = balloon.available.lock();
        collect_completed_request(&mut b);
    }

    if request.state.compare_exchange(Empty, Busy, Acquire, Relaxed).is_err() {
        return;
    }

    // Start with an empty batch and record only pages claimed this time.
    if !request.fill_from_buddy(want) || mem_reclaim().is_err() {
        request.return_claimed_pages_to_buddy();
        request.state.store(Empty, Release);
    }
}

// Both inflation and deflation call this under the balloon lock.
fn collect_completed_request(b: &mut BalloonBlocks) {
    if request.state.load(Acquire) != Done {
        return;
    }
    for range in request.ranges() {
        b.insert(Pages::from_buddy(range)); // from_allocator = true
    }
    request.state.store(Empty, Release);
}
```

<details>
<summary>How the endovisor accepts a batch</summary>

The endovisor trusts vOSTD to keep the submitted ranges unchanged. It copies them once into a preallocated buffer in `klet_inst` so the Linux worker uses exactly the ranges the endovisor validated. The worker signals completion through the shared `ReclaimRequest.state`.

*Proposed endovisor pseudocode.*

```c
int mem_reclaim(struct klet_inst *inst)
{
    size_t n = inst->reclaim_req->nr_ranges;
    if (!n || n > RECLAIM_MAX_RANGES)
        return -EINVAL;

    // Reserve the sandbox's preallocated slot until the worker finishes.
    if (!try_claim_reclaim_slot(inst))
        return -EBUSY;

    memcpy(inst->reclaim_ranges, inst->reclaim_req->ranges,
           n * sizeof(inst->reclaim_ranges[0]));

    // Check that the ranges are disjoint and cover only backed data pages
    // in this sandbox with no live tenant mappings.
    if (!validate_ranges(inst, inst->reclaim_ranges, n)) {
        release_reclaim_slot(inst);
        return -EINVAL;
    }

    queue_reclaim(inst, n);
    return 0;
}
```

</details>

#### Automatic balloon resizing

**Checking watermarks.** vOSTD uses the number of free pages in the buddy allocator to decide when to grow or shrink the sandbox.

vOSTD already calls [`GlobalFrameAllocator::alloc()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L54-L59) to allocate frames and [`dealloc()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L260-L271) to return them. It checks the low watermark after a successful allocation and the high watermark after a release. This keeps resizing decisions inside vOSTD without adding a background thread or changing OSTD's public interfaces.

**Counting free pages.** Asterinas's buddy allocator already [tracks its free memory](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/lib.rs#L48-L56), but the [`GlobalFrameAllocator` interface](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L144-L176) does not expose this information.

To preserve the existing interface, vOSTD maintains one `free_pages` counter of type `AtomicUsize` per sandbox. All vCPUs share this counter and update it as pages enter or leave the buddy allocator.

**Memory watermarks.** To avoid frequent resizing as memory demand fluctuates, vOSTD uses two thresholds inspired by [Linux's memory watermarks](https://docs.kernel.org/mm/physical_memory.html#zone-structure). At startup, vOSTD sets `low` and `high` based on the sandbox's maximum memory capacity.

- **When `free_pages < low`**, vOSTD deflates the balloon to obtain more physical pages from Linux.
- **When `free_pages > high`**, vOSTD inflates the balloon to return excess physical pages to Linux.

Both operations aim to bring `free_pages` back to `(low + high) / 2`. This leaves room for subsequent allocations and releases without immediately triggering another resize.

**Concurrent watermark checks.** Several vCPUs may notice that `free_pages` has crossed a watermark and each try to resize the sandbox by the same amount.

To avoid duplicate requests, vOSTD uses the atomic flag [`Balloon.resizing`](#balloon-data-structure). Only the vCPU that sets it with `compare_exchange()` rechecks `free_pages` and initiates a resize if needed. Other vCPUs skip this watermark check. The vCPU that set the flag clears it before returning, even on failure.

**Frame allocation.** OSTD's `FrameAllocOptions` calls `GlobalFrameAllocator::alloc()` in both [`alloc_frame_with()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L54-L68) and [`alloc_segment_with()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L79-L104). In vOSTD, both methods make that call through a private helper. The `GlobalFrameAllocator` interface and Asterinas's `FrameAllocator` implementation stay unchanged.

- **On success**, vOSTD checks the low watermark. The caller keeps its allocation even if vOSTD cannot replenish the free pages.
- **On failure**, vOSTD bypasses `resizing` and tries to [deflate the balloon](#splitting-and-merging-balloon-blocks). It requests enough pages for the allocation plus any shortfall below the target, then retries the same layout once.

*Proposed vOSTD pseudocode. The single-page path is shown in full. `alloc_segment_with()` passes its multi-page layout to the same helper before calling `Segment::from_unused()`.*

```rust
impl FrameAllocOptions {
    pub fn alloc_frame_with<M: AnyFrameMeta>(&self, metadata: M) -> Result<Frame<M>> {
        let layout = Layout::from_size_align(PAGE_SIZE, PAGE_SIZE).unwrap();
        let paddr = Self::alloc_pages(layout)?;
        let frame = Frame::from_unused(paddr, metadata).unwrap();
        if self.zeroed {
            zero(paddr, 1);
        }
        Ok(frame)
    }

    fn alloc_pages(layout: Layout) -> Result<Paddr> {
        let allocator = get_global_frame_allocator();
        let n = layout.size() / PAGE_SIZE;
        let paddr = match allocator.alloc(layout) {
            Some(addr) => addr,
            None => {
                let target = (low + high) / 2;
                let free = free_pages.load(Relaxed);
                deflate(n + target.saturating_sub(free));
                allocator.alloc(layout).ok_or(Error::NoMemory)?
            }
        };

        free_pages.fetch_sub(n, Relaxed);
        check_low_watermark();
        Ok(paddr)
    }
}
```

The balloon uses the allocator directly for its own transfers. These transfers update `free_pages` without triggering another watermark check.

**Frame deallocation.** Linux keeps a reference to the host page even while it is free in the sandbox. vOSTD therefore uses `MetaSlot.ref_count` to track its own references. Before returning a page to the buddy allocator, vOSTD must ensure that no previous user can still access it through a mapping, cached translation, reference or pin.

In OSTD, [`Frame::drop()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L259-L275) returns a page only when it drops the last reference. [`UniqueFrame::drop()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/unique.rs#L160-L169) already owns the page exclusively. In vOSTD, both call `dealloc_page()` after destroying the frame's metadata. [`Segment::drop()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/segment.rs#L52-L69) already drops each frame individually, so it needs no change.

*Proposed vOSTD pseudocode for returning one page to the buddy allocator.*

```rust
fn dealloc_page(paddr: Paddr) {
    // Count the page before another vCPU can allocate it.
    free_pages.fetch_add(1, Relaxed);
    get_global_frame_allocator().dealloc(paddr, PAGE_SIZE);
    check_high_watermark();
}
```

If `free_pages` exceeds `high`, vOSTD tries to inflate the balloon. For example, with 220 free pages and a target of 150, the balloon requests 70 pages and [asks Linux to reclaim them asynchronously](#interaction-with-linux). **The allocator chooses which pages to return**, so the batch need not include the page just freed.

### Managing kernel mappings

**Reserving the address range.** At sandbox creation, the endovisor reserves a contiguous range of [`memory_max` bytes](../the-endovisor-uapi.md#klet_create) in the host kernel virtual address space. It initially backs only `memory_initial` bytes of that range with host physical pages.

The entire range stays reserved for the sandbox's lifetime. The endovisor can then add or remove host pages without changing the `Paddr` of any live allocation.

Linux uses [`struct vm_struct`](https://github.com/torvalds/linux/blob/v6.12/include/linux/vmalloc.h#L52-L64) to describe the reserved kernel virtual address range. We propose adding a `struct vm_struct *grant_area` field to `struct klet_inst`, which represents one sandbox in the endovisor.

*Proposed endovisor pseudocode for reserving the range before mapping the initial pages.*

```c
inst->grant_area = kernelet_reserve_memory(inst->memory_max);
if (!inst->grant_area)
    return -ENOMEM;

base = (unsigned long)inst->grant_area->addr;
```

The endovisor reads the range's starting address (`base`) from `grant_area->addr` and passes `base` and `memory_max` to vOSTD.

**Preparing kernel page tables.** `mem_assign()` may run while its caller holds a spinlock, so it must not sleep. Linux [uses `GFP_KERNEL` to allocate pages for kernel PTEs](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/pgalloc.h#L7-L26), which [can put the caller to sleep](https://docs.kernel.org/6.12/core-api/memory-allocation.html#get-free-page-flags).

The endovisor therefore prepares kernel page tables for **the entire `memory_max` range** at sandbox creation. PTEs for pages without physical backing remain empty. As the sandbox grows, `mem_assign()` can fill these PTEs without allocating additional page tables.

*Proposed Linux helper in `mm/vmalloc.c`, in pseudocode.*

```c
struct vm_struct *kernelet_reserve_memory(unsigned long size)
{
    struct vm_struct *area = get_vm_area(size, VM_SPARSE);
    if (!area)
        return NULL;

    if (apply_to_page_range(&init_mm, (unsigned long)area->addr,
                            size, NULL, NULL)) {
        free_vm_area(area);
        return NULL;
    }
    return area;
}
```

[`get_vm_area()`](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L3145-L3162) reserves the kernel virtual address range with [`VM_SPARSE`](https://github.com/torvalds/linux/blob/v6.12/include/linux/vmalloc.h#L40), allowing individual pages to remain unmapped.

[`apply_to_page_range()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2979-L2988) allocates missing page tables in the kernel address space (`init_mm`). Passing a [`NULL` callback](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2798-L2822) leaves the PTEs in the newly reserved range empty.

**Assigning host pages.** For each sandbox page `i` requested through [`mem_assign()`](#interaction-with-linux), the endovisor performs three steps.

1. **Find the empty PTE.** [Look up `base + i × PAGE_SIZE`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pat/set_memory.c#L709-L746) in the kernel page tables. Verify that the 4 KiB PTE is empty and `meta[i].page` is `NULL`.
2. **Allocate and map a host page.** Request a zeroed physical page using [`GFP_NOWAIT`](https://docs.kernel.org/6.12/core-api/memory-allocation.html#get-free-page-flags) to avoid direct reclaim. If allocation succeeds, [install the mapping](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L497-L512) in the existing PTE.
3. **Link the metadata.** Set `meta[i].page` to point to the host page's `struct page` and store a [back pointer](#translating-addresses-for-hardware-mappings) to `meta[i]` in `page->index`.

*Proposed endovisor pseudocode for one page. The caller validates the sandbox data address and excludes concurrent lookups and changes to this assignment.*

```c
int assign_page(struct klet_inst *inst, unsigned long addr)
{
    unsigned long base = (unsigned long)inst->grant_area->addr;
    unsigned long i = (addr - base) / PAGE_SIZE;
    struct klet_meta_slot *meta = (void *)base;

    // 1. Find the empty PTE.
    unsigned int level;
    pte_t *pte = lookup_address(addr, &level);
    if (!pte || level != PG_LEVEL_4K)
        return -EINVAL;
    if (!pte_none(ptep_get(pte)) || meta[i].page)
        return -EINVAL;

    // 2. Allocate and map a host page.
    struct page *page = alloc_page(GFP_NOWAIT | __GFP_ZERO | __GFP_ACCOUNT);
    if (!page)
        return -ENOMEM;

    set_pte_at(&init_mm, addr, pte, mk_pte(page, PAGE_KERNEL));
    flush_cache_vmap(addr, addr + PAGE_SIZE);

    // 3. Link the metadata.
    page->index = (unsigned long)&meta[i];
    meta[i].page = page;
    return 0;
}
```

**vOSTD can hand a page to the buddy allocator only after all three steps succeed.** If allocation fails partway through a batch, `mem_assign()` [returns the number of pages successfully assigned](#interaction-with-linux).

**Reclaiming host pages asynchronously.** Once the balloon takes free pages from the buddy allocator, Asterinas no longer needs to access their contents. The endovisor can therefore reclaim the underlying host pages asynchronously.

Removing kernel mappings requires [invalidating cached translations across CPUs](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L1060-L1078). To let the requesting vCPU continue without waiting for the TLB flush, the endovisor delegates this work to its existing Linux workqueue (`klet_wq` in `endovisor/main.c`).

[`mem_reclaim()`](#interaction-with-linux) returns success as soon as the endovisor accepts the request. The Linux worker sets `request.state` to `Done` only after it has removed the mappings, flushed the TLB and released the host pages.

While reclamation is pending, vOSTD blocks new allocations, mappings and host page lookups for the requested pages. **Only after reading `Done` with an `Acquire` load can vOSTD return their addresses to the [balloon list](#balloon-data-structure) for future expansion.**

**Sharing a reclaim queue.** Each sandbox occupies a distinct range in the same host kernel address space. The endovisor can therefore batch reclaim requests from multiple sandboxes and perform a single TLB flush for the entire batch.

The endovisor maintains a global reclaim queue with at most one [pending request](#interaction-with-linux) per sandbox. It schedules the same work item (`reclaim_work`) on `klet_wq` for every submission, so [only one worker drains the queue at a time](https://docs.kernel.org/6.12/core-api/workqueue.html#non-reentrance-conditions).

**One TLB flush per batch.** The worker collects all pending reclaim requests into a batch under the queue's spinlock, then releases the lock. Requests arriving later form the next batch.

The worker clears PTEs **only within the requested ranges**. Following [Linux's handling of deferred `vmap` invalidations](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L2257-L2268), it issues a single TLB flush covering the span from the lowest start address to the highest end address. Mappings in the gaps remain intact.

On x86, a sufficiently large span may trigger a [full TLB flush](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L1060-L1078).

Linux's [`vunmap_range()`](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L479-L484) flushes the TLB after each range it unmaps. We propose adding `kernelet_unmap_ranges()` to `mm/vmalloc.c` so it can reuse the [internal `vunmap_range_noflush()` helper](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L430-L468) and defer the TLB flush until it has unmapped every range in the batch.

*Proposed Linux helper in pseudocode. The worker supplies the validated ranges.*

```c
void kernelet_unmap_ranges(ranges)
{
    unsigned long start = ULONG_MAX, end = 0;

    for_each_range(r, ranges) {
        unsigned long limit = r.start + r.nr_pages * PAGE_SIZE;

        // Remove mappings without flushing the TLB.
        flush_cache_vunmap(r.start, limit);
        vunmap_range_noflush(r.start, limit);

        // Track the address span of the entire batch.
        start = min(start, r.start);
        end = max(end, limit);
    }

    // Flush the TLB once for the entire batch.
    if (start < end)
        flush_tlb_kernel_range(start, end);
}
```

**Completing each request.** After the TLB flush completes, the worker processes each sandbox's request separately. For each page, it clears both metadata pointers (`meta[i].page` and `page->index`) and releases the host page. Once it has released all pages in the request, it sets `request.state` to `Done`.

The kernel page tables remain allocated for future `mem_assign()` calls.

*Proposed endovisor worker in pseudocode.*

```c
// Unmap the entire batch and wait for the shared TLB flush.
batch = take_pending_requests();
wait_for_outstanding_users_and_lookups(batch);
kernelet_unmap_ranges(validated_ranges(batch));

// Complete each sandbox's request separately.
while ((inst = pop_request(&batch))) {
    struct klet_meta_slot *meta = inst->grant_area->addr;

    for_each_requested_page(i, inst) {
        struct page *page = meta[i].page;
        meta[i].page = NULL;
        page->index = 0;
        __free_page(page);
    }

    smp_store_release(&inst->reclaim_req->state, RECLAIM_DONE);
    release_reclaim_slot(inst);
}
```

### Reclaiming memory at sandbox shutdown

A [forced shutdown](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#sandbox-shutdown) can stop Asterinas before it releases its memory. Since the endovisor maintains `MetaSlot.page` for every sandbox page, it can scan `MetaSlot[]` to find every remaining host page in the grant without relying on Asterinas's memory allocators.

The endovisor reclaims sandbox memory in three steps.

1. **Stop memory operations.** Stop all vCPUs, remove any queued reclaim request for this sandbox and wait for ongoing assignments and reclamation to finish.
2. **Release data pages.** Remove the remaining data mappings, flush the TLB and wait for outstanding users. For each data page with a non-`NULL` `meta[i].page`, clear [both metadata pointers](#translating-addresses-for-hardware-mappings) and release the host page.
3. **Release the metadata array.** Keep `MetaSlot[]` mapped until the scan is complete. Release the pages holding the array last, then free the reserved kernel virtual address range.

## Open questions

### Checkpoint and restore

**Address stability.** If the endovisor restores each sandbox page at its original [kernel virtual address](#setting-up-sandbox-physical-memory), the page keeps its `Paddr` even if Linux supplies a different host physical page. Saved pointers to heap objects and `MetaSlot` entries then need no address adjustment.

**Preserving the virtual address range.** After a checkpoint, Linux may reclaim the sandbox's physical pages. If the endovisor also [releases the reserved virtual address range](#reclaiming-memory-at-sandbox-shutdown), another sandbox may occupy it before restore.

Should the endovisor keep the range reserved for the lifetime of the checkpoint?

**Snapshot consistency.** A checkpoint may begin while the [balloon is resizing](#automatic-balloon-resizing). Even after the sandbox's vCPUs stop, a Linux worker may still be reclaiming host pages.

How should the endovisor and vOSTD suspend resizing and finish outstanding requests before capturing a consistent snapshot?

How should we rebuild [`MetaSlot.page`, `page.back_ptr` and the hardware page-table entries](#translating-addresses-for-hardware-mappings) for the new host pages before resuming the sandbox?

## Decision and follow-up

Pending review.
