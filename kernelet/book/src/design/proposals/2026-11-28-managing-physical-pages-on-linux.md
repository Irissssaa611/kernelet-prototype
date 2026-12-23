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

[![Pages 0–7 hold 512 MetaSlot entries. Frame.ptr points to meta[8]. Its page field points to vmemmap[700], which describes the host page mapped at base + 32 KiB.](../../images/sandbox-memory-layout.png)](../../images/sandbox-memory-layout.png)

<figcaption>For sandbox page 8, <code>Frame.ptr</code> points to the fixed slot <code>meta[8]</code>. Its <code>page</code> field points to the Linux descriptor for host page 700.</figcaption>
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

**Finding a frame's metadata from a PTE.** [Native OSTD](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L25-L30) uses the physical page number in the PTE directly as the `MetaSlot` array index. In Kernelet, the PTE contains a host page number, while the array uses sandbox page numbers. Linux can assign any available host page to a sandbox page, so vOSTD cannot calculate the array index from the host PFN alone.

In the [example above](#proposed-change), `vmemmap[700].back_ptr` points to `meta[8]`, and `meta[8].page` points back to `vmemmap[700]`. This lets [`query()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/vm_space.rs#L735-L755) borrow the frame and [`unmap()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/vm_space.rs#L475-L505) release the mapping's reference without a separate reverse index.

Only the endovisor writes these two pointers. It sets them when [assigning a host page](#managing-kernel-mappings) and clears them before releasing the page during [reclaim](#interaction-with-linux) or [sandbox shutdown](#reclaiming-memory-at-sandbox-shutdown). vOSTD reads them only while the assignment is stable.

`back_ptr` is Kernelet's name for [one word available to the page owner](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L42-L49). On the proposed x86-64 layout it occupies the [`index` field](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L103-L108) at byte offset 32. vOSTD may read it only for a tracked RAM mapping whose host page remains assigned to the sandbox. Linux can use that word for other purposes on unrelated pages.

*Proposed vOSTD pseudocode. Check that the address identifies a slot in the current sandbox's array before reading the slot. Reject a mismatch in either direction.*

```rust
let page = pfn_to_page(pte.pfn());
let offset = page.back_ptr().addr().checked_sub(meta.as_ptr().addr())?;
let stride = size_of::<MetaSlot>();
if offset % stride != 0 {
    return None;
}
let slot = meta.get(offset / stride)?;
if slot.page() != page {
    return None;
}
Some(slot)
```

### Cooperative physical memory management

**Motivation.** A sandbox's memory demand varies throughout its lifetime. Allocating enough host physical memory to accommodate its peak demand would waste memory whenever actual usage is low. We therefore want the sandbox to acquire and release host physical pages dynamically.

**Strawman: demand paging.** One approach is to reserve the sandbox's virtual address range and allocate host pages upon kernel-mode page faults. However, this introduces additional fault-handling overhead. It also leaves Linux unaware of which pages Asterinas has returned to its buddy allocator.

**Our approach.** We take advantage of the co-design of vOSTD and the endovisor. Since vOSTD already manages frame allocation, it can explicitly request host pages before handing frames to Asterinas and return unused pages to Linux. This allows the sandbox's physical memory consumption to grow and shrink without relying on kernel-mode page faults.

#### Overview

We propose to implement a **memory balloon** inside vOSTD. At startup, Linux supplies only the host pages needed to initialize the sandbox. Afterwards, each sandbox page is in one of three states.

| State | Host page | Held by |
| --- | --- | --- |
| Backed | Mapped | Asterinas, in use or free in the buddy allocator |
| Unbacked | None | The balloon, on its list of blocks available for deflation |
| Reclaiming | Being removed by Linux | The balloon, which allocated the pages from the buddy allocator and handed them to the endovisor |

<figure class="diagram" id="balloon-architecture">

[![vOSTD calls the FrameAllocator registered by Asterinas for ordinary frame requests. The balloon uses the free page count to decide when to request or release host pages through the endovisor.](../../images/balloon-architecture.png)](../../images/balloon-architecture.png)

<figcaption>The buddy allocator and the balloon share one sandbox address space. As pages move between them, the endovisor changes the host mappings. Each sandbox page keeps its address and its entry in the <code>MetaSlot</code> array, which stays mapped throughout execution.</figcaption>
</figure>

Ordinary frame allocations use Asterinas's buddy allocator inside the kernelet. To adjust how much host memory the sandbox uses, the balloon [submits a batch of ranges to the endovisor](#interaction-with-linux).

- **Deflation (growing memory).** The endovisor allocates and maps host pages for a batch of unbacked pages before returning. Filling an empty PTE needs no TLB invalidation on other CPUs, so the caller can afford to wait. vOSTD then gives the pages to the buddy allocator.
- **Inflation (shrinking memory).** The balloon allocates a batch of pages from the buddy allocator, as any other caller would, and asks the endovisor to remove their host pages. The endovisor queues the request and returns immediately. Removing a mapping requires TLB invalidation on every CPU. Waiting for it would keep the calling vCPU in Linux, possibly while it holds a guest spinlock that other vCPUs spin on. A Linux worker unmaps and [returns the backing pages](#managing-kernel-mappings) later. Once vOSTD sees that the request has completed, it adds the pages to the balloon's list.

Drawing on [Linux's memory watermarks](https://docs.kernel.org/mm/physical_memory.html#zone-structure), vOSTD uses the free page count to decide [when to resize the balloon](#automatic-balloon-resizing). If a frame allocation fails, the caller can request more pages even while another vCPU is resizing the balloon.

**Invariant.** Every page in the buddy allocator has a host page mapped at its sandbox address. A page enters the buddy allocator only after `mem_assign()` maps it. Pages the balloon allocates for inflation join its list, and become available for deflation, only after Linux has finished reclaiming them. Asterinas can therefore allocate and use frames without checking whether a host page is present.

#### Balloon data structure

The balloon keeps its unbacked pages on a linked list, in the same way as OSTD's [buddy allocator](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/chunk.rs#L110-L130) keeps its free blocks. Consecutive pages form a block, and only the first page's `MetaSlot` holds a list node, a `Link<BalloonMeta>`. A 2 MiB block therefore needs one node rather than 512. The `MetaSlot` array stays mapped throughout the sandbox's lifetime, so the balloon can maintain the list even though the pages themselves have no host backing.

*Proposed vOSTD data structures.*

```rust
struct Balloon {
    /// Only one vCPU at a time may resize the balloon in response to a watermark.
    resizing: AtomicBool,

    /// Protects the list and the request state shared by all vCPUs.
    available: SpinLock<BalloonBlocks, LocalIrqDisabled>,

    /// Pages allocated for inflation, in memory shared with the endovisor.
    reclaim: &'static ReclaimRequest,
}

struct BalloonBlocks {
    /// One list node per block.
    blocks: LinkedList<BalloonMeta>,

    /// Total number of pages in the list.
    nr_pages: usize,

    /// Tracks who may use the sandbox's single reclaim request.
    request_state: ReclaimState,
}

enum ReclaimState {
    Empty,    // A vCPU can claim the request.
    Filling,  // One vCPU is preparing or submitting the request.
    InFlight, // The endovisor accepted it. Check `done` before reuse.
}

struct BalloonMeta {
    /// Number of consecutive sandbox pages in this block.
    nr_pages: usize,

    /// Whether the balloon acquired this block through `FrameAllocator::alloc()`.
    from_allocator: bool,
}

impl_frame_meta_for!(BalloonMeta);
```

`BalloonMeta.nr_pages` gives the length of one block. `BalloonBlocks.nr_pages` counts all pages on the list.

**Pages under reclaim stay off the list.** A vCPU can take any listed block for deflation. To prevent it from reusing an address while Linux is still unmapping it, vOSTD keeps those ranges in a [shared reclaim request](#interaction-with-linux) until Linux finishes.

**Why track `request_state`?** While one vCPU fills a new request, `done` may still describe the previous batch. Changing `Empty` to `Filling` under the list lock gives that vCPU exclusive access. Other vCPUs check `done` only in `InFlight`. Under the same lock, one vCPU adds the completed batch to the list and resets the state to `Empty`, so the batch enters the list exactly once.

**vOSTD releases the lock before calling the buddy allocator or the endovisor.** Other vCPUs can take disjoint blocks for deflation while Linux processes a request. A second inflation attempt skips the busy request without waiting.

**Why track the origin of each block?** OSTD's [`GlobalFrameAllocator`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L156-L175) accepts `add_free_memory()` only for pages never added to the allocator, and `dealloc()` only for pages obtained through `alloc()`. On deflation, vOSTD therefore calls `add_free_memory()` for pages held since startup (`from_allocator = false`) and `dealloc()` for pages the balloon allocated for inflation (`from_allocator = true`).

#### Page ownership

Like the buddy allocator, the balloon's [`LinkedList<BalloonMeta>`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L31-L34) owns only the first page of each block, through a `UniqueFrame<Link<BalloonMeta>>`. The other pages need protection of their own. In native OSTD, a free page carries `REF_COUNT_UNUSED`, and acquiring one by mistake still yields real memory. A balloon page has no host page, so a `Frame` created over it would fault on first access, in Linux kernel mode. vOSTD therefore marks the remaining pages with a new `ref_count` value, `REF_COUNT_BALLOON`, and both [frame acquisition paths](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L233-L280) reject it.

For example, a block covering sandbox pages 100–199 has the following layout.

| Page | `MetaSlot.ref_count` | `MetaSlot.storage` |
| --- | --- | --- |
| 100 | `REF_COUNT_UNIQUE` | `Link<BalloonMeta>` |
| 101–199 | `REF_COUNT_BALLOON` | Available for balloon bookkeeping |

The rejection must be explicit in `get_from_in_use()`. `get_from_unused()` already accepts only `REF_COUNT_UNUSED` and needs no change. `get_from_in_use()`, however, treats every value other than `REF_COUNT_UNUSED`, `REF_COUNT_UNIQUE` and `0` as a live reference count, so without a new arm it would try to increment `REF_COUNT_BALLOON`.

*Proposed vOSTD pseudocode for `get_from_in_use()`. `REF_COUNT_BALLOON` is a new reserved value next to `REF_COUNT_UNUSED` and `REF_COUNT_UNIQUE`.*

```rust
match slot.ref_count.load(Relaxed) {
    REF_COUNT_BALLOON => return Err(Busy), // The balloon owns this page.
    REF_COUNT_UNUSED => return Err(Unused),
    REF_COUNT_UNIQUE => return Err(Unique),
    0 => return Err(Busy),
    count => increment(count),
}
```

Pages allocated for inflation face the same risk, because Linux may remove their host pages at any moment after the request is submitted. vOSTD marks each of them `REF_COUNT_BALLOON` before adding it to the request. When the request completes and the pages join the list, the first page of each block becomes a list node, and the remaining pages keep their marking.

*Proposed vOSTD pseudocode.*

```rust
// Claim each page before submission. Abort the batch if any claim fails.
page.try_claim(REF_COUNT_UNUSED, REF_COUNT_BALLOON)?;

// After completion, only the head of each merged block needs a list node.
block.head.init_balloon_node(block.nr_pages, from_allocator = true);
```

#### Splitting and merging balloon blocks

**Taking pages for deflation.** Under the balloon's lock, a vCPU takes the first block on the list. If the block is no larger than it needs, it removes the whole block, list node included. Otherwise it **splits pages off the tail**, because the list node lives in the first page: taking the tail leaves the node in place and only shortens the block. The caller owns the pages it took, together with their [`from_allocator` flag](#balloon-data-structure), until the endovisor returns.

For example, vCPU 0 takes the last 20 pages of a block covering pages 100–199. It shortens the block to 100–179 before releasing the lock. While Linux maps pages 180–199, vCPU 1 can take pages 160–179 from the same block.

<figure class="diagram" id="balloon-deflation">

[![The block's head stays at page 100 as its tail moves from page 199 to 179. The endovisor maps host pages for sandbox pages 180–199.](../../images/balloon-blocks.png)](../../images/balloon-blocks.png)

<figcaption>Taking pages 180–199 from the balloon reserves their addresses. vOSTD gives them to the buddy allocator only after <code>mem_assign()</code> maps them.</figcaption>
</figure>

*Proposed vOSTD pseudocode. The caller holds the balloon's lock.*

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

**Adding pages to the list.** Pages join the list in two cases: `mem_assign()` fails to map them, or a reclaim request completes. Both cases **merge the pages with adjacent blocks**. Large blocks keep later requests to few ranges and hand the buddy allocator contiguous memory.

To find the block that ends just below the new pages, vOSTD needs the first page of that block. The **last page of every multi-page block records its first page**, so the lookup takes constant time instead of a walk of the list.

*Proposed vOSTD layout for the last page of a multi-page block.*

```rust
struct BalloonTailMeta {
    /// Sandbox address of the first page in this block.
    head: Paddr,
}
```

A single-page block needs only its list node. Two checks guard each merge.

- **The neighbor must still be on the list.** A block that another vCPU has taken for deflation is off the list, but its last page still records its head. Merging with it would put pages that vCPU owns back on the list. OSTD's [`LinkedList::contains()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L146-L151) answers this in constant time from `MetaSlot.in_list`.
- **Both blocks must have the same `from_allocator` value.** Deflation hands the two kinds to the buddy allocator through different functions.

*Proposed vOSTD pseudocode. The caller holds the balloon's lock.*

```rust
// Adds `pages` to the list, merging them with adjacent blocks.
fn insert(pages: Pages) {
    let mut block = pages;

    // Merge with the block that ends just below.
    if let Some(prev) = block_ending_before(pages.start) {
        if can_merge(prev, pages) {
            list.remove(prev);
            block = prev + block;
        }
    }

    // Merge with the block that starts just above.
    if let Some(next) = block_starting_at(pages.end) {
        if can_merge(next, pages) {
            list.remove(next);
            block = block + next;
        }
    }

    list.push(block);
}

// A neighbor qualifies only if it is still on the list and has the same origin.
fn can_merge(neighbor: Block, pages: Pages) -> bool {
    list.contains(neighbor) && neighbor.from_allocator == pages.from_allocator
}
```

#### Interaction with Linux

We propose two [endovisor services](../the-kernelet-abi.md#the-three-tables). **Batching ranges** lets vOSTD enter Linux once for several blocks. Concurrent calls must cover disjoint sandbox addresses.

*Proposed vOSTD interfaces and shared request layout.*

```rust
#[repr(C)]
struct MemoryRange {
    start: Paddr,    // Lowest sandbox address in the range.
    nr_pages: usize, // Number of consecutive 4 KiB pages.
}

#[repr(C)]
struct ReclaimRequest {
    /// Only the endovisor writes this flag.
    done: AtomicBool,
    /// Only the vCPU that claimed the request writes these fields.
    nr_ranges: SyncUnsafeCell<usize>,
    ranges: SyncUnsafeCell<[MemoryRange; RECLAIM_MAX_RANGES]>,
}

fn mem_assign(ranges: &[MemoryRange]) -> Result<usize>;
fn mem_reclaim() -> Result<()>;
```

**Deflation is synchronous.** The buddy allocator can use a page as soon as it receives it. For each page it reports as ready, `mem_assign()` must first establish the mapping and set [both metadata pointers](#translating-addresses-for-hardware-mappings).

**Keep pages already mapped.** Linux can run out of memory mid-batch. `mem_assign()` stops at the first failure and returns `Ok(n)` for the number of pages mapped, or `Err` if none succeeded. It visits ranges in array order and maps each range from high to low addresses. For a [split block](#splitting-and-merging-balloon-blocks), this leaves the unmapped part next to the original block so they can merge if it is still available.

For example, if vOSTD requests 512, 128 and 128 pages and `mem_assign()` returns `Ok(576)`, the buddy allocator receives the entire first range and the upper 64 pages of the second. vOSTD puts the remaining 192 pages back on the balloon list.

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

**Inflation is asynchronous.** The caller may hold a spinlock, so it submits the work without waiting for Linux to [unmap the pages and flush the TLB](#managing-kernel-mappings). Each sandbox has one shared `ReclaimRequest` at an address known to the endovisor. This lets `mem_reclaim()` take no arguments.

**`Ok(())` means the whole batch was accepted.** If validation fails, `mem_reclaim()` returns `Err` and vOSTD returns all pages to the buddy allocator. Otherwise the endovisor clears `done` and queues the batch. The worker sets `done` only after releasing every host page.

<figure class="diagram" id="balloon-inflation">

[![The balloon takes pages 180–199 from the buddy allocator. The endovisor queues the request and returns. A Linux worker removes the mappings, flushes the TLB, frees the host pages and sets the shared completion flag.](../../images/balloon-reclaim.png)](../../images/balloon-reclaim.png)

<figcaption>The vCPU can continue as soon as <code>mem_reclaim()</code> returns. Pages 180–199 stay off the balloon list until vOSTD reads <code>true</code> from <code>ReclaimRequest.done</code>.</figcaption>
</figure>

*Proposed vOSTD pseudocode. `request` refers to `balloon.reclaim`. Only the vCPU that [claimed the request](#balloon-data-structure) may fill it.*

```rust
fn inflate(want: usize) {
    // Claim the single request before dropping the lock.
    {
        let mut b = balloon.available.lock();
        collect_completed_request(&mut b);
        if b.request_state != Empty {
            return;
        }
        b.request_state = Filling;
    }

    // Start a fresh batch. Submit only if we claimed a nonempty set of pages.
    let ready = request.fill_from_buddy(want);
    let accepted = ready && mem_reclaim().is_ok();
    if !accepted {
        request.return_claimed_pages_to_buddy();
    }

    let mut b = balloon.available.lock();
    b.request_state = if accepted { InFlight } else { Empty };
}

// Both inflation and deflation call this under the balloon lock.
fn collect_completed_request(b: &mut BalloonBlocks) {
    if b.request_state == InFlight && request.done.load(Acquire) {
        for range in request.ranges() {
            b.insert(Pages::from_buddy(range)); // from_allocator = true
        }
        b.request_state = Empty;
    }
}
```

<details>
<summary>How the endovisor accepts a batch</summary>

*Proposed endovisor pseudocode. A private copy ensures that the worker unmaps exactly the ranges the endovisor checked.*

```c
int mem_reclaim(struct klet_inst *inst)
{
    // Reserve the sandbox's preallocated slot until the worker finishes.
    if (!try_claim_reclaim_slot(inst))
        return -EBUSY;

    // Check the count before copying and validate the copy.
    // Each range must be disjoint and cover only backed sandbox data pages
    // with no live tenant mappings.
    if (!copy_and_validate_ranges(inst)) {
        release_reclaim_slot(inst);
        return -EINVAL;
    }

    WRITE_ONCE(inst->reclaim_req->done, false);
    queue_reclaim(inst);
    return 0;
}
```

</details>

#### Automatic balloon resizing

**Checking watermarks.** vOSTD checks the low watermark after allocating frames and the high watermark after returning them to the buddy allocator. A dedicated background task would need an Asterinas [`Thread`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/thread/mod.rs#L182-L185) for [the scheduler to run it](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/sched/sched_class/mod.rs#L219-L222). Checking watermarks on these paths keeps the balloon inside vOSTD and preserves OSTD's public interfaces.

**Counting free pages.** The buddy allocator [tracks its free memory](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/lib.rs#L48-L56), but [`GlobalFrameAllocator`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L144-L176) does not expose this information. To check watermarks without changing the interface, vOSTD maintains one `AtomicUsize` per sandbox, shared by all vCPUs.

**Memory watermarks.** To avoid frequent resizing as memory demand fluctuates, vOSTD sets two watermarks at startup based on the sandbox's maximum memory capacity.

- **Below `low`.** vOSTD deflates the balloon to obtain more pages from Linux.
- **Above `high`.** vOSTD inflates the balloon to return excess pages to Linux.

Both operations target `(low + high) / 2` free pages, leaving room for subsequent allocations and releases without immediately triggering another resize.

**Concurrent watermark checks.** Several vCPUs may observe the same shortage or surplus and together request or return too many pages. To prevent this, **only one vCPU at a time may resize the balloon in response to a watermark**.

The vCPU that sets [`Balloon.resizing`](#balloon-data-structure) with `compare_exchange()` rechecks the free page count. It clears the flag immediately if no resize is needed, or after deflating the balloon or submitting a reclaim request. While Linux reclaims the pages, [`request_state`](#balloon-data-structure) prevents a second submission. Other vCPUs can still deflate the balloon using available blocks.

**Frame allocation.** vOSTD checks the result of `GlobalFrameAllocator::alloc()` in both [`alloc_frame_with()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L54-L59) and [`alloc_segment_with()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L79-L96).

- **On success**, vOSTD checks the low watermark and tries to replenish free memory if needed. Failure to obtain additional pages does not affect the current allocation.
- **On failure**, vOSTD bypasses `resizing` and tries to deflate the balloon using [available blocks](#splitting-and-merging-balloon-blocks). It retries the original allocation once and returns `Error::NoMemory` if the retry fails.

**Frame deallocation.** Linux keeps a reference to the backing page even when the frame is free, so vOSTD tracks its own users in `MetaSlot.ref_count`. Before returning a frame to the buddy allocator, vOSTD must ensure that no previous user can still access it through a mapping, cached translation, reference or pin.

After [`Frame::drop()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L259-L275) or [`UniqueFrame::drop()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/unique.rs#L160-L169) calls `dealloc()`, vOSTD checks the high watermark. If the free page count exceeds `high`, vOSTD tries to inflate the balloon by taking a batch of free pages from the buddy allocator and [asking Linux to reclaim them asynchronously](#interaction-with-linux). The batch need not include the page just freed.

### Managing kernel mappings

**Reserving the address range.** At sandbox creation, the endovisor reserves a contiguous kernel virtual address range of [`memory_max` bytes](../the-endovisor-uapi.md#klet_create). Linux initially backs only `memory_initial` bytes with physical pages. Reserving the entire range allows the sandbox to grow and shrink without changing its `Paddr` values.

We propose adding a `struct vm_struct *grant_area` field to `struct klet_inst`, the endovisor's per-sandbox structure, to hold Linux's [descriptor for the reserved range](https://github.com/torvalds/linux/blob/v6.12/include/linux/vmalloc.h#L52-L64).

*Proposed endovisor pseudocode for reserving the range before mapping the initial pages.*

```c
inst->grant_area = kernelet_reserve_memory(inst->memory_max);
if (!inst->grant_area)
    return -ENOMEM;

base = (unsigned long)inst->grant_area->addr;
```

The endovisor passes `base` and `memory_max` to vOSTD and keeps the range reserved until sandbox shutdown.

**Preparing kernel page tables.** A frame allocation can trigger `mem_assign()` while the caller holds a spinlock. Even if the host data page is ready, mapping it may require a new page to hold the PTEs. Linux [allocates that page with `GFP_KERNEL`](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/pgalloc.h#L7-L26), which [can put the caller to sleep](https://docs.kernel.org/6.12/core-api/memory-allocation.html#get-free-page-flags).

At sandbox creation, the endovisor therefore prepares kernel page tables for **the entire `memory_max` range**. For example, if the limit is 1 GiB and Linux initially maps 128 MiB, the PTEs for the remaining 896 MiB already exist but are empty. As the sandbox grows, `mem_assign()` can fill those PTEs without allocating page tables.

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

[`get_vm_area()`](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L3145-L3162) reserves the range with [`VM_SPARSE`](https://github.com/torvalds/linux/blob/v6.12/include/linux/vmalloc.h#L40) so individual pages can remain unmapped. [`apply_to_page_range()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2979-L2988) allocates missing page tables in the host kernel address space (`init_mm`). With a [`NULL` callback](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2798-L2822), it leaves the leaf PTEs empty until the endovisor maps the data pages.

**Assigning host pages.** For each sandbox page `i` in a [`mem_assign()` request](#interaction-with-linux), the endovisor performs three steps.

1. **Find the empty PTE.** [Look up the sandbox address](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pat/set_memory.c#L709-L746) in the kernel page tables. Check that it has an empty 4 KiB PTE and that `meta[i].page` is still `NULL`.
2. **Allocate and map a zeroed host page.** Use [`GFP_NOWAIT`](https://docs.kernel.org/6.12/core-api/memory-allocation.html#get-free-page-flags) to avoid direct reclaim. If allocation succeeds, [install the mapping](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L497-L512) in the existing PTE.
3. **Link the two descriptors.** Set `meta[i].page` to point to the host's `struct page` and store the [back pointer](#translating-addresses-for-hardware-mappings) to `meta[i]` in `page->index`.

*Proposed endovisor pseudocode for one page. The caller validates the sandbox data address and excludes concurrent lookups and changes to this assignment.*

```c
int assign_page(struct klet_inst *inst, unsigned long addr)
{
    unsigned long base = (unsigned long)inst->grant_area->addr;
    unsigned long i = (addr - base) / PAGE_SIZE;
    struct klet_meta_slot *meta = (void *)base;

    unsigned int level;
    pte_t *pte = lookup_address(addr, &level);
    if (!pte || level != PG_LEVEL_4K)
        return -EINVAL;
    if (!pte_none(ptep_get(pte)) || meta[i].page)
        return -EINVAL;

    struct page *page = alloc_page(GFP_NOWAIT | __GFP_ZERO | __GFP_ACCOUNT);
    if (!page)
        return -ENOMEM;
    set_pte_at(&init_mm, addr, pte, mk_pte(page, PAGE_KERNEL));
    flush_cache_vmap(addr, addr + PAGE_SIZE);

    page->index = (unsigned long)&meta[i];
    meta[i].page = page;
    return 0;
}
```

**vOSTD can give the page to the buddy allocator only after all three steps succeed.** If allocation fails partway through a batch, `mem_assign()` [reports only the pages already assigned](#interaction-with-linux).

**Reclaiming host pages asynchronously.** Once the balloon takes free pages from the buddy allocator, Asterinas can continue running while Linux reclaims them. Removing kernel mappings requires [invalidating cached translations across CPUs](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L1060-L1078). To avoid making the caller wait, the endovisor defers this work to its existing Linux workqueue (`klet_wq` in `endovisor/main.c`).

[`mem_reclaim()`](#interaction-with-linux) returns success as soon as the endovisor accepts the request. Until vOSTD observes `request.done` with an `Acquire` load, it keeps these pages [off the balloon's list](#balloon-data-structure) and blocks new allocations, mappings and host page lookups for them.

**Sharing a reclaim queue.** All sandboxes share one queue so requests from different sandboxes can share a single cross-CPU TLB flush. Each `struct klet_inst` preallocates space for one [validated request](#interaction-with-linux). The endovisor schedules the same work item (`reclaim_work`) on `klet_wq` for every submission, so [only one worker drains the queue at a time](https://docs.kernel.org/6.12/core-api/workqueue.html#non-reentrance-conditions).

**One TLB flush per batch.** The worker takes all pending requests under the queue's spinlock and releases the lock. Later requests form the next batch. Following [Linux's handling of deferred `vmap` invalidations](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L2257-L2268), the worker clears PTEs **only within each requested range**, then flushes the TLB once from the lowest start address to the highest end address. Mappings in the gaps stay intact. On x86, a wide span can trigger a [full TLB flush](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L1060-L1078).

*Proposed Linux helper in `mm/vmalloc.c`, in pseudocode. The worker passes the validated ranges to this helper because [`vunmap_range_noflush()` is internal to Linux's memory manager](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L430-L442).*

```c
void kernelet_unmap_ranges(ranges)
{
    unsigned long start = ULONG_MAX, end = 0;

    for_each_range(r, ranges) {
        unsigned long limit = r.start + r.nr_pages * PAGE_SIZE;
        flush_cache_vunmap(r.start, limit);
        vunmap_range_noflush(r.start, limit);
        start = min(start, r.start);
        end = max(end, limit);
    }
    if (start < end)
        flush_tlb_kernel_range(start, end);
}
```

**Completing each request.** The worker keeps the page tables for future `mem_assign()` calls. Only after the flush returns can it clear `page->index` and `meta[i].page` and release each host page. It then signals completion separately to each sandbox.

*Proposed endovisor worker in pseudocode.*

```c
batch = take_pending_requests();
wait_for_outstanding_users_and_lookups(batch);
kernelet_unmap_ranges(validated_ranges(batch));

while ((inst = pop_request(&batch))) {
    clear_pointers_and_release_pages(inst);
    smp_store_release(&inst->reclaim_req->done, true);
    release_reclaim_slot(inst);
}
```

### Reclaiming memory at sandbox shutdown

Even after a [forced shutdown](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#sandbox-shutdown), the endovisor can find every remaining host page in the grant by scanning `MetaSlot[]`, independently of Asterinas's allocators.

The endovisor stops the vCPUs, removes any queued reclaim request for this sandbox and waits for in-flight assignments and reclamation to finish. It removes the remaining data mappings, invalidates cached translations and waits for outstanding users. For each data page with a non-`NULL` `meta[i].page`, it clears [both pointers](#translating-addresses-for-hardware-mappings) and releases the host page.

The endovisor keeps `MetaSlot[]` mapped throughout the scan. It releases the pages holding the array last, then frees the reserved kernel virtual address range.

## Open questions

### Checkpoint and restore

Restoring sandbox memory at the same [kernel virtual addresses](#setting-up-sandbox-physical-memory) preserves the sandbox's `Paddr` values and the addresses of its heap objects and `MetaSlot` entries. Linux may supply different host physical pages on restore.

How can we capture a consistent snapshot while the [balloon is resizing](#automatic-balloon-resizing)? How should we rebuild [`MetaSlot.page`, `page.back_ptr` and the hardware page-table entries](#translating-addresses-for-hardware-mappings) for the new host pages before resuming the sandbox?

## Decision and follow-up

Pending review.
