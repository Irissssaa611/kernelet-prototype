# 2026-11-28 Physical memory management in Kernelet

<a id="2026-11-28-managing-physical-pages-on-linux"></a>
<a id="2026-11-28-reusing-linux-page-descriptors-for-vostd-metadata"></a>

- Status: Draft
- Author(s): Plucky923
- Discussion: How can Asterinas allocate and recycle memory within a sandbox's grant and resume on a different set of Linux pages?
- Affected chapters: [The grant and the direct map](../the-kernelet-abi.md#the-grant-and-the-direct-map), [Tenant memory on Linux's page tables](../tenant-memory-on-linux-page-tables.md), [What vOSTD adds on top](../what-vostd-adds-on-top.md), and [Stopping a kernelet](../stopping-a-kernelet.md).
- Implementation or experiments: Proposed. The [current endovisor](../the-endovisor-uapi.md#klet_get_stats) supplies a fixed grant.

## Summary

We propose a fixed [sandbox physical address space](#setting-up-sandbox-physical-memory) with a [variable number of host pages](#cooperative-physical-memory-management). vOSTD requests more pages as Asterinas runs low. Under host memory pressure, Linux asks vOSTD to return unused pages. Asterinas keeps the same addresses even if Linux supplies different host pages on [restore](#checkpoint-and-restore).

vOSTD keeps one 64-byte `MetaSlot` per sandbox page. A new `page` field in each slot points to the Linux descriptor of the current host page or holds `NULL` when the sandbox page has no backing.

## Problem and motivation

We want Asterinas to manage the [physical memory Linux grants each sandbox](../the-kernelet-abi.md#the-grant-and-the-direct-map) with its own frame and heap allocators. This raises three challenges.

**Physical contiguity.** Asterinas's [buddy allocator](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/set.rs#L59-L85) and [`Segment`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/segment.rs#L13-L35) rely on consecutive physical addresses. If Linux supplies scattered pages, a multi-page allocation can fail even when enough memory is free.

**Address stability.** Asterinas [caches physical addresses](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/cache.rs#L13-L31) and keeps pointers to frame metadata and heap objects. After [checkpoint and restore](#checkpoint-and-restore), these addresses and pointers must still identify the same allocations even if Linux supplies different physical pages.

**Dynamic memory allocation.** A sandbox's memory demand varies over time. Allocating enough memory at startup for peak demand leaves pages idle when demand falls. A running sandbox should be able to request more pages from Linux and return unused pages without disturbing live allocations.

## Proposed change

At sandbox creation, the endovisor reserves a contiguous range of host kernel virtual addresses. vOSTD uses this range as the sandbox's physical address space. Each sandbox physical address (`Paddr`) is numerically equal to its corresponding host kernel virtual address (`Vaddr`).

The size of this range sets the sandbox's memory limit. The endovisor can map scattered host pages at consecutive sandbox addresses and [change how much memory backs the range](#cooperative-physical-memory-management) without moving live allocations.

<figure class="diagram" id="grant-layout">

[![Pages 0–7 hold 512 MetaSlot entries. Frame.ptr points to meta[8]. The page field points to vmemmap[700], whose back_ptr points back to meta[8]. Host page 700 backs sandbox page 8 at base + 32 KiB.](../../images/sandbox-memory-layout.png)](../../images/sandbox-memory-layout.png)

<figcaption>To map sandbox page 8, vOSTD follows <code>meta[8].page</code> to <code>vmemmap[700]</code>. Given host page number 700 from a PTE, it follows <code>vmemmap[700].back_ptr</code> to <code>meta[8]</code>.</figcaption>
</figure>

### Setting up sandbox physical memory

Throughout the Asterinas kernel, `Paddr` denotes a sandbox physical address. To access a mapped sandbox page, the kernel uses the same numerical value as a host kernel virtual address. We use `HostPaddr` for the host physical address that vOSTD needs when [building a hardware page-table entry](#translating-addresses-for-hardware-mappings).

In the figure above, sandbox pages 8 and 9 have consecutive `Paddr` values, `base + 32 KiB` and `base + 36 KiB`. Asterinas can manage them as a single [`Segment`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/segment.rs#L13-L35). The CPU translates loads and stores through the host kernel page tables to host pages 700 and 1200, respectively.

This proposal covers ordinary 4 KiB pages on native Linux v6.12 x86-64. It does not guarantee host physical contiguity for DMA or huge mappings.

**Sizing the metadata array.** Even an unmapped sandbox page needs a `MetaSlot` so the [balloon](#balloon-data-structure) can track it. vOSTD therefore sizes the array for the sandbox's maximum capacity (`memory_max`). With one 64-byte slot per 4 KiB page, the [2 MiB example](#proposed-change) needs 512 slots. They occupy the first eight pages (32 KiB), which the endovisor keeps mapped throughout the sandbox's lifetime.

**Checking the initial grant.** [`KLET_CREATE`](../the-endovisor-uapi.md#klet_create) rounds both `memory_max` and the initial grant (`memory_initial`) up to multiples of 2 MiB. The array occupies `memory_max / 64` bytes of that grant. We propose that `KLET_CREATE` return `-EINVAL` if the remaining memory is insufficient to boot the kernelet. For example, with `memory_max = 16 GiB`, the array alone needs 256 MiB, so an initial grant of 128 MiB is too small.

At startup, the endovisor maps the array and initializes each slot's `page` pointer. vOSTD initializes the remaining fields and gives the buddy allocator only free pages that already have host backing. The array itself stays out of the buddy allocator.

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

Asterinas can [map a frame into user space](#translating-addresses-for-hardware-mappings) before the kernel touches its contents. Waiting for a kernel page fault to allocate the host page would be too late. When Asterinas frees the frame, Linux still sees a page assigned to the sandbox. vOSTD and the endovisor therefore coordinate both allocation and reclaim explicitly.

#### Overview

At startup, Linux backs [`memory_initial` bytes](#setting-up-sandbox-physical-memory). vOSTD gives the buddy allocator the free pages in this region. A **memory balloon** holds the remaining sandbox addresses, which have no host pages yet.

- **Growth (deflation).** When the buddy allocator runs low, vOSTD takes addresses from the balloon. The endovisor maps host pages there **before** vOSTD gives the pages to the allocator.
- **Reclaim (inflation).** Under host memory pressure, Linux calls the [endovisor's shrinker](#registering-a-linux-shrinker). The endovisor asks vOSTD for a number of pages. vOSTD takes free pages from the allocator and returns their addresses to the balloon **only after** Linux releases the host pages.

<figure class="diagram" id="balloon-architecture">

[![When free pages fall below the low watermark, vOSTD calls mem_assign() to grow the sandbox. Under host memory pressure, the endovisor's shrinker selects a sandbox and sends a virtual interrupt. vOSTD takes free pages from the buddy allocator and submits their ranges through mem_reclaim().](../../images/balloon-architecture.png)](../../images/balloon-architecture.png)

<figcaption>vOSTD initiates <a href="#automatic-balloon-resizing">growth</a>. During <a href="#registering-a-linux-shrinker">reclaim</a>, Linux decides how many pages to request and vOSTD chooses which pages to return.</figcaption>
</figure>

#### Balloon data structure

Like the [buddy allocator](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/chunk.rs#L110-L130), the balloon groups consecutive sandbox pages into blocks. It stores one list node, `Link<BalloonMeta>`, in the first page's [`MetaSlot`](#setting-up-sandbox-physical-memory). The slot stays accessible even when the page itself has no mapping.

*Proposed vOSTD data structures.*

```rust
struct Balloon {
    available: SpinLock<BalloonBlocks, LocalIrqDisabled>,
    resizing: AtomicBool, // Only one vCPU responds to the low watermark.
    shared: &'static BalloonShared,
}

struct BalloonBlocks {
    blocks: LinkedList<BalloonMeta>, // Only blocks ready for deflation.
}

struct BalloonMeta {
    nr_pages: usize,      // Length of this block in sandbox pages.
    from_allocator: bool,  // True if the balloon obtained it through alloc().
}

impl_frame_meta_for!(BalloonMeta);
```

**Why record the block's origin?** The [`GlobalFrameAllocator` contract](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L156-L175) allows `add_free_memory()` only once for a given page. After mapping a block, vOSTD uses `add_free_memory()` for pages held since startup and `dealloc()` for pages it previously took through `alloc()`.

##### Page ownership

The [list](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L31-L34) owns a `UniqueFrame` for the block's first page (`REF_COUNT_UNIQUE`). vOSTD marks every other page `REF_COUNT_BALLOON`. Otherwise, [`Frame::from_unused()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L114-L126) could claim an unmapped page by address without consulting the allocator.

[`get_from_unused()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L233-L248) already requires `REF_COUNT_UNUSED`. vOSTD must also make [`get_from_in_use()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L267-L300) reject `REF_COUNT_BALLOON` as busy.

When vOSTD removes a list node, it must keep the unmapped page reserved. Native [`UniqueFrame::drop()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/unique.rs#L160-L169) and [`reset_as_unused()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/unique.rs#L110-L117) cannot run here because they [construct a `VmReader`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L414-L435) that [requires readable memory](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/io/mod.rs#L384-L393).

##### Splitting and merging balloon blocks

vOSTD takes pages from the end of a block so the list node stays in place. Taking pages 180–199 from block 100–199 leaves 80 pages. For a multi-page block, the last slot holds `BalloonTailMeta { head: Paddr }`. The new tail, `meta[179]`, records the address of page 100. Taking the entire block removes the node.

<figure class="diagram" id="balloon-deflation">

[![The block's head stays at page 100 as its tail moves from page 199 to 179. The endovisor maps host pages for sandbox pages 180–199.](../../images/balloon-blocks.png)](../../images/balloon-blocks.png)

<figcaption>Taking pages 180–199 from the balloon reserves their addresses. vOSTD gives them to the buddy allocator only after <code>mem_assign()</code> maps them.</figcaption>
</figure>

If [`mem_assign()`](#interaction-with-linux) maps only pages 190–199, vOSTD gives those ten pages to the allocator and returns pages 180–189 to the balloon. The tail record in `meta[179]` points to the block starting at 100, so vOSTD can merge the two ranges into 100–189.

**Merge only adjacent blocks with the same origin.** Under the list lock, vOSTD checks [list membership](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L146-L151), current length and `from_allocator`. A tail record alone cannot prove adjacency. If another vCPU took pages 160–179, the block starting at 100 now ends at 159.

#### Growing the sandbox {#automatic-balloon-resizing}

OSTD's `FrameAllocOptions` calls `GlobalFrameAllocator::alloc()` in both [`alloc_frame_with()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L54-L68) and [`alloc_segment_with()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L79-L104). In vOSTD, both methods make that call through a private helper. The `GlobalFrameAllocator` interface and Asterinas's `FrameAllocator` implementation stay unchanged.

*Proposed vOSTD helper in `FrameAllocOptions`.*

```rust
fn alloc_pages(layout: Layout) -> Result<Paddr> {
    let allocator = get_global_frame_allocator();
    let n = layout.size() / PAGE_SIZE;
    let paddr = match allocator.alloc(layout) {
        Some(addr) => addr,
        None => {
            deflate(n);
            allocator.alloc(layout).ok_or(Error::NoMemory)?
        }
    };

    balloon.shared.free_pages.fetch_sub(n, Relaxed);
    check_low_watermark();
    Ok(paddr)
}
```

**On allocation failure**, vOSTD calls `deflate(n)` without waiting for another vCPU's refill. It retries once and returns `Error::NoMemory` if the allocator still cannot satisfy the layout. Even a [single-page request](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/cache.rs#L17-L21) can require [eight consecutive pages to refill an empty per-CPU cache](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/cache.rs#L46-L68).

**After a successful allocation**, vOSTD checks the low watermark (`low`). At startup it sets `low` and a higher refill target (`target`) based on `memory_max`. The gap lets the allocator serve more requests between refills.

If `free_pages < low`, one vCPU claims `resizing` with `compare_exchange()`, rechecks the count and refills toward `target` if needed. It clears the flag even on failure. Other vCPUs continue without waiting, and the original allocation remains valid.

**Counting free pages.** [`GlobalFrameAllocator`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L144-L176) does not expose the [allocator's free count](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/lib.rs#L48-L56). vOSTD subtracts pages after successful allocation and counts them **before** `dealloc()` or `add_free_memory()` makes them available to other vCPUs. Balloon transfers update this same count without triggering another watermark check.

**Frame deallocation.** When [`Frame::drop()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L259-L275) or [`UniqueFrame::drop()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/unique.rs#L160-L169) returns a page to the allocator, its host page stays mapped. Only a [Linux reclaim request](#registering-a-linux-shrinker) can trigger inflation.

<details>
<summary>How deflation handles a partially mapped batch</summary>

A vCPU reserves ranges under the list lock and saves their origins. It releases the lock before calling the endovisor or the allocator, so vCPUs can grow disjoint ranges in parallel. Only pages mapped by [`mem_assign()`](#interaction-with-linux) become `REF_COUNT_UNUSED`.

*Proposed vOSTD pseudocode.*

```rust
fn deflate(want: usize) {
    let batch = {
        let mut b = balloon.available.lock();
        collect_completed_request(&mut b);
        b.take_batch(want)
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

#### Reclaiming memory under host pressure {#registering-a-linux-shrinker}

<div class="background">

**Linux: shrinkers.** A [shrinker](https://github.com/torvalds/linux/blob/v6.12/include/linux/shrinker.h#L60-L89) gives Linux two callbacks. During memory reclaim, [`shrink_slab()`](https://github.com/torvalds/linux/blob/v6.12/mm/shrinker.c#L652-L671) walks the registered shrinkers. For each one, Linux [calls `count_objects()`](https://github.com/torvalds/linux/blob/v6.12/mm/shrinker.c#L371-L386) to estimate how many objects it can reclaim. Linux then decides [whether to call `scan_objects()` and how many objects to scan](https://github.com/torvalds/linux/blob/v6.12/mm/shrinker.c#L407-L444).

</div>

**Registration.** We propose **one [global shrinker](https://github.com/torvalds/linux/blob/v6.12/mm/shrinker.c#L595-L630) for all sandboxes**. This lets the endovisor divide a single Linux reclaim request among them. Reclaim confined to a non-root memory cgroup does not invoke it.

After creating the [reclaim workqueue](#managing-kernel-mappings), `klet_init()` in `endovisor/main.c` calls `klet_shrinker_init()`. Following the [virtio-balloon driver](https://github.com/torvalds/linux/blob/v6.12/drivers/virtio/virtio_balloon.c#L927-L945), this helper [allocates the shrinker](https://github.com/torvalds/linux/blob/v6.12/mm/shrinker.c#L678-L696), sets its callbacks and [registers it with Linux](https://github.com/torvalds/linux/blob/v6.12/mm/shrinker.c#L738-L759).

*Proposed endovisor pseudocode.*

```c
static struct shrinker *klet_shrinker;

static int klet_shrinker_init(void)
{
    klet_shrinker = shrinker_alloc(0, "kernelet");
    if (!klet_shrinker)
        return -ENOMEM;

    klet_shrinker->count_objects = klet_count_objects;
    klet_shrinker->scan_objects = klet_scan_objects;
    shrinker_register(klet_shrinker);
    return 0;
}
```

On module unload, `klet_exit()` calls [`shrinker_free(klet_shrinker)`](https://github.com/torvalds/linux/blob/v6.12/mm/shrinker.c#L769-L811) to wait for active callbacks before draining and destroying the queue. The same order applies if initialization fails after registration.

**Selecting sandboxes.** Both callbacks skip sandboxes that are starting or stopping, lack a ready vCPU 0, or already have a pending request or a batch in progress. Each object represents one 4 KiB page.

- **`count_objects()` estimates the total.** For each eligible sandbox, the endovisor reads [`BalloonShared`](#interaction-with-linux) and counts free pages above `low`. It returns [`SHRINK_EMPTY`](https://github.com/torvalds/linux/blob/v6.12/include/linux/shrinker.h#L63-L70) if the total is zero.
- **`scan_objects()` requests pages.** The estimate reserves nothing, so the endovisor rechecks the counts in round-robin order. It requests at most [`sc->nr_to_scan` pages](https://github.com/torvalds/linux/blob/v6.12/mm/shrinker.c#L430-L437) across all sandboxes. Only the scan that atomically posts a count sends a [virtual interrupt](../virtual-interrupts.md#bits-in-a-record) to vCPU 0.

**The scan [returns zero](https://github.com/torvalds/linux/blob/v6.12/include/linux/shrinker.h#L72-L78)** because it only sends requests. A [Linux worker](#managing-kernel-mappings) releases the pages asynchronously.

<details>
<summary>How the callbacks divide a scan among sandboxes</summary>

*Proposed callback bodies. The scan holds a reference to each vCPU 0 carrier while posting the request.*

```c
// klet_count_objects()
unsigned long total = 0;
for_each_eligible_sandbox(inst)
    total += pages_above_low(inst);
return total ? total : SHRINK_EMPTY;
```

```c
// klet_scan_objects()
unsigned long remaining = sc->nr_to_scan;
unsigned int start = READ_ONCE(next_slot);
for_each_eligible_sandbox_from(inst, vcpu0, start) {
    if (!remaining)
        break;
    unsigned long n = min3(remaining, pages_above_low(inst), RECLAIM_MAX_PAGES);
    if (!n || !try_post_count(&inst->balloon_shared->reclaim, n))
        continue;

    klet_virq_raise(vcpu0, KLET_VIRQ_BALLOON);
    remaining -= n;
    WRITE_ONCE(next_slot, (inst->slot + 1) % KLET_MAX_SANDBOXES);
}
return 0;
```

</details>

<figure class="diagram" id="balloon-inflation">

[![Under memory pressure, the endovisor's shrinker requests 20 pages in BalloonShared and interrupts vCPU 0. vOSTD rechecks the free page count and submits pages 180–199. A Linux worker unmaps them, flushes the TLB, releases the host pages and signals Done. On the next resize, vOSTD adds the range to the balloon list.](../../images/balloon-reclaim.png)](../../images/balloon-reclaim.png)

<figcaption>Linux asks for 20 pages. vOSTD selects pages 180–199. Once the worker signals <code>Done</code>, the next resize moves those addresses onto the balloon list.</figcaption>
</figure>

**vCPU 0 selects one batch.** The proposed `KLET_VIRQ_BALLOON` uses bit 4, which [stays pending while masked](../virtual-interrupts.md#when-a-bit-is-delivered). On delivery, `run_handlers()` calls `inflate()`. It rechecks `free_pages` because other vCPUs may have allocated pages since the scan.

**vOSTD reserves each page before submission.** A caller could still [claim a page by address](#page-ownership) after the balloon takes it from the allocator. `prepare_batch()` atomically changes each selected slot from `REF_COUNT_UNUSED` to `REF_COUNT_BALLOON`. It fails if no pages are available or any claim fails. vOSTD then undoes only its own claims and submits nothing.

*Proposed vOSTD pseudocode. The handler can submit a partial batch. It never waits for the worker.*

```rust
fn inflate() {
    let request = &balloon.shared.reclaim;
    collect_completed_request(&mut balloon.available.lock());
    let Some(want) = request.try_claim() else { return };

    let limit = want.min(pages_above_low());
    if limit == 0 {
        request.state.store(pack(Empty, 0), Release);
        return;
    }

    // Start a fresh batch and reserve each selected page.
    if !request.prepare_batch(limit) || mem_reclaim().is_err() {
        request.return_claimed_pages_to_buddy();
        request.state.store(pack(Empty, 0), Release);
    }
}
```

**After acceptance, the handler must not write the state again.** The worker may already have published `Done`. Until vOSTD sees `Done`, the ranges stay in the request and off the balloon list so no vCPU can reuse an address that Linux is still unmapping.

#### Interaction with Linux

The two proposed [endovisor services](../the-kernelet-abi.md#the-three-tables) operate on batches of sandbox addresses. Ranges must be disjoint within a batch and across concurrent calls.

*Proposed vOSTD interfaces.*

```rust
#[repr(C)]
struct MemoryRange {
    start: Paddr,     // First sandbox page, page-aligned.
    nr_pages: usize,  // Number of consecutive 4 KiB pages.
}

fn mem_assign(ranges: &[MemoryRange]) -> Result<usize>;
fn mem_reclaim() -> Result<()>;
```

**`mem_assign()` is synchronous.** It borrows the ranges for the call, processes them in order and stops at the first failure. Within each range it maps pages from high to low addresses so any unmapped pages remain adjacent to the [original block](#splitting-and-merging-balloon-blocks). `Ok(n)` reports how many pages now have a mapping and [both metadata pointers](#translating-addresses-for-hardware-mappings). `Err` means no pages were mapped.

**`mem_reclaim()` submits the ranges in `BalloonShared.reclaim`.** The endovisor copies 1 to `RECLAIM_MAX_RANGES` entries into a preallocated buffer in `klet_inst`. It checks that the ranges are disjoint and cover only backed data pages in this sandbox with no live tenant mappings. Validation and submission must not sleep. `Ok(())` means the batch was accepted. On `Err`, nothing was queued and vOSTD returns the pages to the allocator.

**Shared memory.** At creation the endovisor stores the address of `BalloonShared` in `inst->balloon_shared` and passes it to vOSTD through a new [`BootArgs` field](../the-kernelet-abi.md#the-three-tables), `pub balloon_shared: u64`. vOSTD initializes the record before the shrinker can select the sandbox. Only vOSTD updates `free_pages`.

*Proposed shared layout.*

```rust
#[repr(C)]
struct BalloonShared {
    free_pages: AtomicUsize,
    low: AtomicUsize,
    reclaim: ReclaimRequest,
}

#[repr(C)]
struct ReclaimRequest {
    state: AtomicUsize,
    nr_ranges: SyncUnsafeCell<usize>,
    ranges: SyncUnsafeCell<[MemoryRange; RECLAIM_MAX_RANGES]>,
}
```

**Why combine the phase and count?** Each sandbox has one request. Linux can post the next count while the previous batch still occupies `ranges`. The low two bits of `state` encode the phase (`Empty = 0`, `Busy = 1`, `Done = 2`). The upper bits hold the unclaimed page count. The initial state is `(Empty, 0)`.

| Operation | Atomic transition |
| --- | --- |
| The shrinker posts `n` pages before raising the interrupt. | `(Empty, 0) → (Empty, n)` or `(Done, 0) → (Done, n)` |
| vCPU 0 claims the request and gains exclusive access to fill `ranges`. | `(Empty, n) → (Busy, 0)` |
| The worker releases the host pages and publishes completion. | `(Busy, 0) → (Done, 0)` |
| vOSTD adds the completed ranges to the balloon list. | `(Done, n) → (Empty, n)`, including `n = 0` |

`try_post_count()` and `try_claim()` each use a compare-and-exchange on the whole word with `n > 0`. An empty or rejected batch returns to `(Empty, 0)`.

**Collect each batch once.** Both `inflate()` and `deflate()` check for `Done` under the list lock. The first vCPU to see it adds the completed ranges to the list and clears only the phase bits, preserving any new count.

*Proposed vOSTD pseudocode. The caller holds the list lock.*

```rust
fn collect_completed_request(b: &mut BalloonBlocks) {
    let request = &balloon.shared.reclaim;
    const PHASE_MASK: usize = 0b11;
    if request.state.load(Acquire) & PHASE_MASK != Done as usize {
        return;
    }
    for range in request.ranges() {
        b.insert(Pages::from_buddy(range)); // from_allocator = true
    }
    request.state.fetch_and(!PHASE_MASK, Release);
}
```

#### Managing kernel mappings

**Reserving the range.** The endovisor reserves [`memory_max` bytes](../the-endovisor-uapi.md#klet_create) with [`get_vm_area()`](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L3145-L3162) and [`VM_SPARSE`](https://github.com/torvalds/linux/blob/v6.12/include/linux/vmalloc.h#L40). It keeps the resulting [`struct vm_struct *`](https://github.com/torvalds/linux/blob/v6.12/include/linux/vmalloc.h#L52-L64) in `klet_inst.grant_area` and passes `grant_area->addr` and `memory_max` to vOSTD.

**Preparing kernel page tables.** Asterinas's heap allocator may [request a frame](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/heap/slab.rs#L95-L101) with [local interrupts disabled](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/heap-allocator/src/allocator.rs#L292-L304), so [`mem_assign()` must not sleep](../what-vostd-adds-on-top.md#the-rule-about-sleeping). Linux [allocates kernel PTE tables with `GFP_KERNEL`](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/pgalloc.h#L7-L26), which [can put the caller to sleep](https://docs.kernel.org/6.12/core-api/memory-allocation.html#get-free-page-flags).

The proposed `kernelet_reserve_memory()` helper in `mm/vmalloc.c` therefore calls [`apply_to_page_range()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2979-L2988) on `init_mm` for the entire range at startup. A [`NULL` callback](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2798-L2822) leaves the PTEs empty. The endovisor maps only `memory_initial` bytes and keeps the page tables until shutdown.

**Assigning a page.** The endovisor [checks the 4 KiB PTE](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pat/set_memory.c#L709-L746) and uses [`GFP_NOWAIT`](https://docs.kernel.org/6.12/core-api/memory-allocation.html#get-free-page-flags) to avoid direct reclaim. It excludes concurrent lookups and changes until [the mapping](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L497-L512) and both pointers are in place.

*Proposed endovisor pseudocode for sandbox page `i` at `addr = base + i * PAGE_SIZE`.*

```c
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
```

**Reclaiming pages asynchronously.** A kernel TLB flush can [wait for other CPUs](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L1060-L1078). To let the interrupt handler return promptly, the endovisor queues the batch on a shared [`WQ_MEM_RECLAIM` workqueue](https://docs.kernel.org/6.12/core-api/workqueue.html#flags).

1. Prevent new allocations, mappings and host page lookups for the selected pages. Wait for existing users and lookups to finish.
2. Remove the kernel mappings and **finish the TLB flush before releasing any host page**.
3. For each page, clear [`meta[i].page` and `page->index`](#translating-addresses-for-hardware-mappings), then call `__free_page()`.
4. Call `release_reclaim_slot()` before publishing `Done` with release ordering. The next request can arrive as soon as Linux sees `Done`, so the private buffer must already be reusable.

The endovisor keeps `klet_inst` and `BalloonShared` alive until the worker finishes, even during [shutdown](#reclaiming-memory-at-sandbox-shutdown).

<details>
<summary>How sandboxes can share a TLB flush</summary>

All sandboxes share the host kernel address space. The worker can group pending requests and flush once for the entire batch. Linux's [`vunmap_range()`](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L479-L484) flushes after every range, so we propose a helper in `mm/vmalloc.c` that calls [`vunmap_range_noflush()`](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L430-L468) for each validated range.

The helper clears PTEs **only in the requested ranges**. A [single flush](https://github.com/torvalds/linux/blob/v6.12/mm/vmalloc.c#L2257-L2268) covers the lowest start address through the highest end address. Mappings in the gaps stay intact. On x86, Linux may choose a [full flush](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/tlb.c#L1060-L1078) for a large span.

*Proposed Linux helper in pseudocode.*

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

</details>

#### Reclaiming memory at sandbox shutdown

The endovisor maintains `MetaSlot.page` for every sandbox page, so it can recover all remaining host pages even after a [forced shutdown](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#sandbox-shutdown).

1. **Stop memory operations.** Exclude the sandbox from new shrinker requests. Stop its vCPUs and cancel any queued reclaim request for this sandbox. Wait for active shrinker callbacks, reclaim work and other memory operations to finish before freeing [`BalloonShared`](#interaction-with-linux).
2. **Release data pages.** Remove the remaining data mappings, flush the TLB and wait for outstanding users. Scan `MetaSlot[]` for data pages with a non-`NULL` `meta[i].page`. For each one, clear [both metadata pointers](#translating-addresses-for-hardware-mappings) and release the host page.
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
