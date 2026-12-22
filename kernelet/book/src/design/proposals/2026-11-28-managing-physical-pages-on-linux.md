# 2026-11-28 Physical memory management in Kernelet

<a id="2026-11-28-managing-physical-pages-on-linux"></a>
<a id="2026-11-28-reusing-linux-page-descriptors-for-vostd-metadata"></a>

- Status: Draft
- Author(s): Plucky923
- Discussion: How can Asterinas allocate and recycle memory within a sandbox's grant and resume on a different set of Linux pages?
- Affected chapters: [The grant and the direct map](../the-kernelet-abi.md#the-grant-and-the-direct-map), [Tenant memory on Linux's page tables](../tenant-memory-on-linux-page-tables.md), [What vOSTD adds on top](../what-vostd-adds-on-top.md), and [Stopping a kernelet](../stopping-a-kernelet.md).
- Implementation or experiments: We checked the [Linux page descriptors](#how-linux-manages-physical-pages) and [Rust layout](#data-frame-metadata). The allocator changes remain a proposal. [Checkpoint and restore](#checkpoint-and-restore) remains an open question.

## Summary

We propose to give Asterinas a [contiguous physical address space](#setting-up-sandbox-physical-memory) of a fixed size. Linux can supply host pages at startup or [on demand](#on-demand-allocation). Asterinas manages the free memory, heap and frame references within that space. Linux can supply different pages on [restore](#checkpoint-and-restore) without changing the addresses Asterinas uses.

vOSTD stores frame metadata in [Linux's page descriptors](#data-frame-metadata) and takes any additional storage from the grant itself. Linux manages [page tables](#page-table-metadata) separately.

## Problem and motivation

Linux [grants each sandbox a set of physical pages](../the-kernelet-abi.md#the-grant-and-the-direct-map). We want Asterinas to manage those pages with its own frame and heap allocators, preserving OSTD's safety guarantees [without calling Linux for each allocation or release](../the-kernelet-abi.md#three-small-services). Using host physical addresses directly creates two problems.

**Allocating memory.** Linux may grant scattered pages. For a pipe's default 64 KiB buffer, Asterinas asks its frame allocator for [16 consecutive 4 KiB pages](#frameallocator). If the grant contains no such block, allocation fails even when the entire grant is free.

**[Checkpoint and restore](#checkpoint-and-restore).** We want Linux to reclaim the grant after a checkpoint. On restore, Linux may supply different pages. Even if we restore the pipe's contents at the same kernel virtual address, its saved [`Segment`](#segment) would still refer to the old host physical addresses.

## How Asterinas manages physical memory

Suppose Asterinas uses host physical addresses for `Paddr`. Consider a sandbox that receives every other page in a large range, starting with pages 100, 102 and 104. On [restore](#checkpoint-and-restore), Linux places the contents of page 100 on page 300.

### Frame

A [`Frame<M>`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L82-L94) holds a reference to a single physical page. It stores a pointer to the page's `MetaSlot`, which contains the reference count and metadata of type `M`.

```rust
#[repr(transparent)]
pub struct Frame<M: AnyFrameMeta + ?Sized> {
    ptr: *const MetaSlot,
    _marker: PhantomData<M>,
}
```

Each `Frame` identifies its page independently. Asterinas can therefore hold frames for pages 100 and 102 even though page 101 is outside the grant.

Native OSTD [uses the slot's array index as the physical page number](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L25-L37). Here, `meta_base` is the kernel virtual address of slot 0.

*Native [`frame.paddr()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L235-L239) in pseudocode.*

```rust
let page_number = (frame.ptr.addr() - meta_base) / size_of::<MetaSlot>();
let paddr = page_number * PAGE_SIZE;
```

If the restored `Frame` still points to slot 100, `frame.paddr()` returns `100 * PAGE_SIZE` even though the data now resides on page 300.

Does every caller of `frame.paddr()` need the new host address? Consider a [cached file page](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/vm/page_cache/cache_page.rs#L69-L81).

**Waiting for the page lock.** The file cache calls `frame.paddr()` directly. It uses the low eight bits of the page number to [select a wait queue](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/vm/page_cache/cache_page.rs#L186-L202).

*Native queue selection in pseudocode.*

```rust
let page_number = frame.paddr() / PAGE_SIZE;
let queue = &PAGE_WAIT_QUEUES[page_number & 0xff];
```

Page number 100 still works after restore as long as [waiters and the thread releasing the lock use the same queue](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/vm/page_cache/cache_page.rs#L419-L442).

**Mapping the page.** The [fault handler](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/vm/vmar/vm_mapping.rs#L538-L569) calls [`cursor.map(frame, map_prop)`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/vm_space.rs#L364-L378). Native OSTD [takes the address from `frame.paddr()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/vm_space.rs#L705-L712) and [encodes it in the page-table entry](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/page_table/node/pte_state.rs#L43-L52).

*Native page-table entry construction in pseudocode.*

```rust
let paddr = frame.paddr();
let pte = make_pte(paddr, map_prop);
```

If `frame.paddr()` still returns `100 * PAGE_SIZE` after restore, the CPU would access host page 100. The file data is now on page 300.

### Segment

A [`Segment<M>`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/segment.rs#L13-L35) holds a reference to each page in a contiguous physical address range. It stores only the start and end addresses.

```rust
#[repr(transparent)]
pub struct Segment<M: AnyFrameMeta + ?Sized> {
    // Invariant: `range.start < range.end`.
    range: Range<Paddr>,
    _marker: core::marker::PhantomData<M>,
}
```

OSTD [iterates over the frames](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/segment.rs#L365-L377) and [releases their references](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/segment.rs#L52-L69) by stepping through the range one page at a time.

*Address of page `i` in the segment, in pseudocode. The first page has index 0.*

```rust
let paddr = segment.range.start + i * PAGE_SIZE;
```

For a segment starting at page 100, `i = 1` gives page 101. A single two-page segment therefore cannot represent host pages 100 and 102 directly.

**Does the pipe need consecutive host pages?** OSTD's [`Segment::writer()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/untyped.rs#L76-L103) converts the start of the segment to a kernel virtual address. The [pipe writer](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/util/ring_buffer.rs#L59-L63) then advances by a byte offset.

*Destination of a pipe write, in pseudocode.*

```rust
let base = paddr_to_vaddr(segment.range.start);
let destination = base + offset;
```

The pipe needs consecutive kernel virtual addresses to access the bytes. Even if pages 100 and 102 are adjacent in kernel virtual memory, `Segment` still needs consecutive `Paddr` values to track their references.

**Scope.** We leave huge pages and DMA outside this proposal. A single [2 MiB hardware mapping](https://github.com/torvalds/linux/blob/v6.12/Documentation/mm/page_tables.rst#L254-L258) on x86-64 requires a contiguous, 2 MiB-aligned host physical range. Some DMA transfers [require contiguous host memory](https://github.com/torvalds/linux/blob/v6.12/Documentation/core-api/dma-api.rst#L263-L268). Others can use scattered pages through [scatter-gather lists or an IOMMU](https://github.com/torvalds/linux/blob/v6.12/Documentation/core-api/dma-api.rst#L375-L410).

### FrameAllocator

Asterinas's `FrameAllocator` manages free pages with a buddy allocator and [caches small blocks on each CPU](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/cache.rs#L123-L138).

**Fragmentation limits the size of an allocation.** The allocator can [manage separate ranges](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/pools/mod.rs#L108-L114). It [merges two blocks](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/set.rs#L36-L54) only when both are free, have the same size and form a buddy pair.

*Native [buddy address calculation](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/chunk.rs#L187-L198) in pseudocode. A block of order `n` contains [2ⁿ pages](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/chunk.rs#L13-L16).*

```rust
let block_size = (1 << order) * PAGE_SIZE;
let buddy_addr = addr ^ block_size;
```

Page 100's buddy is page 101. With only even-numbered pages, no pair can merge. The pipe's [64 KiB buffer](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/fs/pipe/common.rs#L361-L384) needs [an aligned block of 16 pages](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/set.rs#L59-L85), so [`alloc_segment(16)` fails](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L70-L96) and [`RingBuffer::new()` panics](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/libs/ring-buffer/src/lib.rs#L91-L104). Even a single-page request can fail because [refilling an empty cache requires eight consecutive pages](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/cache.rs#L46-L68).

**Restore can invalidate saved addresses.** Suppose a CPU [caches the address of free page 102](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/cache.rs#L13-L31) before a checkpoint. On restore, Linux supplies a contiguous range starting at page 300. If the cache still holds the old address, a later allocation [can return page 102](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/cache.rs#L50-L53), which lies outside the new grant.

The same problem arises on the buddy free lists. Each free block stores its [list node in the `MetaSlot` of its first page](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/chunk.rs#L146-L157). When OSTD removes a node, it [derives the block's address from the slot's position](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L283-L291). A saved link to slot 102 would still identify page 102.

### HeapAllocator

Asterinas's `HeapAllocator` divides [each slab page into fixed-size slots](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/heap/slab.rs#L95-L117) for small objects. [Large objects](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/heap-allocator/src/allocator.rs#L292-L304) require a contiguous `Segment`. With only even-numbered pages, [an 8 KiB allocation fails](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/heap/slot.rs#L82-L100) because it needs two consecutive pages.

**Address stability.** Kernel objects hold pointers to other heap objects. These pointers must still reach the same objects after restore. When freeing an object, OSTD also uses its pointer to recover a physical address.

*Native [`HeapSlot::paddr()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/heap/slot.rs#L125-L128) in pseudocode.*

```rust
let paddr = ptr as Vaddr - LINEAR_MAPPING_BASE_VADDR;
```

The allocator uses this address to [find the slab page](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/heap-allocator/src/slab_cache.rs#L157-L165) or [reconstruct the segment](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/heap/slot.rs#L117-L123). Suppose Linux restores a slab from host page 100 to page 300 at the same kernel virtual address. The saved pointer still reaches the object, but subtracting the same base still yields an address on page 100.

### Physical page metadata

Native OSTD [allocates an array](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L456-L483) of [64-byte `MetaSlot` entries](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L75-L122). It uses the physical page number as the array index. As in [`Frame`](#frame), `meta_base` is the kernel virtual address of slot 0.

*Native [`frame_to_meta()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L25-L30) in pseudocode.*

```rust
let page_number = paddr / PAGE_SIZE;
let meta_addr = meta_base + page_number * size_of::<MetaSlot>();
```

**Fragmentation.** The array covers [the entire address range OSTD tracks](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L527-L556), including gaps. If Linux grants every other page, roughly half the slots cover pages outside the grant.

**Address stability.** If Linux restores page 100 to page 300, looking up the new physical address yields slot 300. A saved [`Frame`](#frame) or [free-list link](#frameallocator) can still point to slot 100. Copying the metadata to slot 300 leaves those pointers unchanged.

## How Linux manages physical pages

This design covers ordinary 4 KiB pages on native [Linux v6.12](https://github.com/torvalds/linux/tree/adc218676eef25575469234709c2d87185ca223a) x86-64 with four or five paging levels and `CONFIG_SPARSEMEM_VMEMMAP=y`. It assumes no host extension uses the fields vOSTD borrows. Huge mappings, secondary MMUs and paravirtualized page-table operations such as Xen PV are outside its scope.

When Linux allocates a 4 KiB physical page to a subsystem, the subsystem can use the entire page for its own data. Linux still needs to track the page's state and references to determine when it can reclaim the page.

Linux therefore maintains a separate metadata structure, [`struct page`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L35-L54), for each physical page.

### Locating physical page metadata

<div class="background">

**Linux: `vmemmap` and page frame numbers.** With `CONFIG_SPARSEMEM_VMEMMAP` enabled, Linux organizes its `struct page` descriptors into a virtually contiguous array called [`vmemmap`](https://docs.kernel.org/6.12/mm/memory-model.html#sparsemem). Like OSTD's [`MetaSlot` array](#physical-page-metadata), `vmemmap` uses the physical page frame number (PFN) as its index. For 4 KiB pages, `paddr >> 12` gives the PFN.

```c
#define __pfn_to_page(pfn)	(vmemmap + (pfn))
#define __page_to_pfn(page)	(unsigned long)((page) - vmemmap)
```

*Linux v6.12 [`include/asm-generic/memory_model.h`](https://github.com/torvalds/linux/blob/v6.12/include/asm-generic/memory_model.h#L34-L38).*

</div>

If Linux restores the contents of host page 100 to page 300, the new page's descriptor is at `&vmemmap[300]`. The saved pointer `&vmemmap[100]` still identifies the original host page.

### The 64-byte `struct page`

Different uses of physical pages require different metadata. Linux uses a C `union` to let page owners reuse the same storage.

On the x86-64 configurations we examined, this union occupies **40 of the 64 bytes** in `struct page`. We number its five 8-byte words from 0 to 4.

*Selected fields adapted from Linux v6.12 [`include/linux/mm_types.h`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L72-L187).*

```c
struct page {
	unsigned long flags;
	union {
		struct {                               // Page cache and anonymous pages
			struct list_head lru;          // Words 0 and 1
			struct address_space *mapping; // Word 2
			pgoff_t index;                 // Word 3
			unsigned long private;         // Word 4
		};
		struct {                               // Network page pool
			unsigned long pp_magic;        // Word 0
			struct page_pool *pp;          // Word 1
			unsigned long _pp_mapping_pad; // Word 2
			unsigned long dma_addr;        // Word 3
			atomic_long_t pp_ref_count;    // Word 4
		};
		unsigned long compound_head;           // Word 0
		struct rcu_head rcu_head;              // Words 0 and 1
	};
	union {
		unsigned int page_type;
		atomic_t _mapcount;
	};
	atomic_t _refcount;
	unsigned long memcg_data;
};
```

The layout below assumes `CONFIG_MEMCG=y` and [no additional fields after `memcg_data`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L183-L219).

| Byte offset | Size | Field | Purpose |
| --- | ---: | --- | --- |
| `+0` | 8 B | `flags` | Page state and memory topology |
| `+8` | **40 B** | **Main `union`** | **Five 8-byte words whose meaning depends on the page's role** |
| `+48` | 4 B | `_mapcount` or `page_type` | Mapping count or page type in the same four bytes |
| `+52` | 4 B | `_refcount` | Linux page references |
| `+56` | 8 B | `memcg_data` | Memory cgroup accounting |
| | **64 B** | **Total** | |

### How page owners reuse the same metadata

Consider Word 3 of the union. The page cache uses it to store a page's [index within a file](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L103-L108), while the network page pool uses the same eight bytes to store the page's [DMA address](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L117-L127).

The meaning of these bytes depends on which subsystem owns the page. Can a page owner freely use all 40 bytes of the union?

<details>
<summary>Four Linux layouts at the same offsets, with an example of how Linux finds a PTE lock</summary>

Some subsystems define fields directly in the `struct page` union. Others define a separate C structure, or *overlay*, that interprets the same bytes. The SLUB allocator uses [`struct slab`](https://github.com/torvalds/linux/blob/v6.12/mm/slab.h#L51-L106) and the page-table subsystem uses [`struct ptdesc`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L457-L505).

| Offset | Word | [Page cache](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L81-L116) | [Network `page_pool`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L117-L127) | SLUB | Page table |
| --- | --- | --- | --- | --- | --- |
| `+0` | | `flags` | `flags` | `__page_flags` | `__page_flags` |
| `+8` | 0 | `lru.next` | `pp_magic` | `slab_cache` | `_pt_pad_1` / `pt_list.next` |
| `+16` | 1 | `lru.prev` | `pp` | `slab_list.next` | `pmd_huge_pte` / `pt_list.prev` |
| `+24` | 2 | `mapping` | `_pp_mapping_pad` | `slab_list.prev` | `__page_mapping` |
| `+32` | 3 | `index` | `dma_addr` | `freelist` | `pt_mm` / `pt_index` |
| `+40` | 4 | `private` | `pp_ref_count` | `counters` | `ptl` |
| `+48` | | `_mapcount` | `_mapcount` | `__page_type` | `__page_type` |
| `+52` | | `_refcount` | `_refcount` | `__page_refcount` | `__page_refcount` |
| `+56` | | `memcg_data` | `memcg_data` | `obj_exts` | `pt_memcg_data` |

**One descriptor, two pointer types.** When Linux knows a page holds a page table, it can use `page_ptdesc()` to cast the page's `struct page *` to a `struct ptdesc *`. Both pointers address the same descriptor. The cast allocates no memory and copies no fields.

```c
#define page_ptdesc(p)			(_Generic((p),			\
	const struct page *:		(const struct ptdesc *)(p),	\
	struct page *:			(struct ptdesc *)(p)))
```

*Linux v6.12 [`page_ptdesc()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L515-L517).*

`_Generic` selects the cast from the pointer's C type and preserves `const`. The caller must establish the page's role because the macro never reads `page_type`.

**Finding the PTE lock.** With [split PTE locks](https://docs.kernel.org/6.12/mm/split_page_table_lock.html) enabled, Linux uses this conversion to find the lock for a PTE table.

```c
static inline spinlock_t *pte_lockptr(struct mm_struct *mm, pmd_t *pmd)
{
	return ptlock_ptr(page_ptdesc(pmd_page(*pmd)));
}
```

*Linux v6.12 [`pte_lockptr()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L2936-L2939) with `CONFIG_SPLIT_PTE_PTLOCKS`.*

For a PMD pointing to a PTE table, `pmd_page(*pmd)` returns the table's `struct page *`. After the cast, [`ptlock_ptr()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L2906-L2934) uses `ptdesc->ptl` at offset `+40` (Word 4). It returns the address of the embedded lock or the stored pointer to a separately allocated lock. The same bytes hold the [block order](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L109-L115) in `page->private` when the page heads a free buddy block.

**Checking the layout.** Both views must reach the same Linux reference count. For example, `TABLE_MATCH(_refcount, __page_refcount)` checks at compile time that the two fields have the same offset (`+52` here). The final assertion checks that the entire overlay fits inside `struct page`.

```c
#define TABLE_MATCH(pg, pt) \
    static_assert(offsetof(struct page, pg) == offsetof(struct ptdesc, pt))

TABLE_MATCH(flags, __page_flags);
TABLE_MATCH(mapping, __page_mapping);
TABLE_MATCH(index, pt_index);
TABLE_MATCH(page_type, __page_type);
TABLE_MATCH(_refcount, __page_refcount);

static_assert(sizeof(struct ptdesc) <= sizeof(struct page));
```

*Selected assertions from Linux v6.12 [`include/linux/mm_types.h`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L491-L505).*

</details>

### What can an `alloc_pages()` caller reuse?

<div class="background">

**Linux: allocating a physical page.** A kernel subsystem can request a single page with [`alloc_page(gfp)`](https://github.com/torvalds/linux/blob/v6.12/include/linux/gfp.h#L339), shorthand for [`alloc_pages(gfp, 0)`](https://github.com/torvalds/linux/blob/v6.12/mm/mempolicy.c#L2320-L2334). On success, Linux returns a pointer to the page's `struct page`.

</div>

Consider a private 4 KiB page with no special page type, LRU membership or migration callbacks. Linux [explicitly allows callers of `alloc_pages()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L42-L47) to reuse the five words in the main union of `struct page`, subject to two constraints.

- **Word 0.** Bit 0 must always remain clear because [`PageTail()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L279-L282) uses it to identify tail pages of compound pages.
- **Word 2.** A caller that reuses this word must restore `page->mapping` to `NULL` before freeing the page.

<details>
<summary>Original Linux v6.12 comment on reusing the union</summary>

```text
 * If you allocate the page using alloc_pages(), you can use some of the
 * space in struct page for your own purposes.  The five words in the main
 * union are available, except for bit 0 of the first word which must be
 * kept clear.  Many users use this word to store a pointer to an object
 * which is guaranteed to be aligned.  If you use the same storage as
 * page->mapping, you must restore it to NULL before freeing the page.
```

*Excerpt from Linux v6.12 [`include/linux/mm_types.h`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L42-L47).*

</details>

<details>
<summary>Why Kernelet leaves the other 24 bytes to Linux</summary>

Linux still manages the page while the caller owns its contents. Kernelet leaves the following fields to Linux.

| Field | Size | Why Linux needs it |
| --- | ---: | --- |
| `flags` | 8 B | Tracks [page state](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L81-L110) and identifies the [zone](https://github.com/torvalds/linux/blob/v6.12/include/linux/mmzone.h#L1120-L1124) to which the [allocator returns the page](https://github.com/torvalds/linux/blob/v6.12/mm/page_alloc.c#L2676-L2684). |
| `_mapcount` / `page_type` | 4 B | Counts [user PTEs tracked by reverse mapping](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L168-L177). The [head of a typed folio](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L151-L166) stores its type here. |
| `_refcount` | 4 B | Keeps the page alive while [Linux references](https://github.com/torvalds/linux/blob/v6.12/include/linux/page_ref.h#L65-L90) remain. [Another CPU can hold the last reference](#page-references-pins-and-driver-mappings). |
| `memcg_data` | 8 B | With `CONFIG_MEMCG`, identifies the [memory cgroup charged for the page](https://github.com/torvalds/linux/blob/v6.12/include/linux/memcontrol.h#L476-L489). Zero means no charge. |

**Why can't the caller borrow these fields and restore them before freeing the page?** With [`CONFIG_PROC_PAGE_MONITOR`](https://github.com/torvalds/linux/blob/v6.12/fs/proc/Makefile#L35), Linux can [read them by PFN](https://docs.kernel.org/6.12/admin-guide/mm/pagemap.html) at any time. For example, replacing [`_mapcount == -1`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L1239-L1248) with a private counter initialized to zero would make `/proc/kpagecount` report one mapping on an unmapped page.

```c
// /proc/kpagecount
int mapcount = atomic_read(&page->_mapcount) + 1;

// /proc/kpagecgroup (CONFIG_MEMCG)
unsigned long memcg_data = READ_ONCE(folio->memcg_data);
```

*Linux v6.12 excerpts. [`/proc/kpagecount`](https://github.com/torvalds/linux/blob/v6.12/fs/proc/page.c#L61-L74) reads the [mapping count](https://github.com/torvalds/linux/blob/v6.12/fs/proc/internal.h#L147-L175). [`/proc/kpagecgroup`](https://github.com/torvalds/linux/blob/v6.12/fs/proc/page.c#L291-L303) reads the [accounting field](https://github.com/torvalds/linux/blob/v6.12/include/linux/memcontrol.h#L514-L533) [without taking a page reference](https://github.com/torvalds/linux/blob/v6.12/mm/memcontrol.c#L247-L274).*

</details>

### Why leave `page->mapping` unused? {#global-pfn-walkers-and-union-constraints}

<div class="background">

**Linux: memory compaction.** To make room for a contiguous allocation, Linux scans physical memory for pages it can move. It [looks up each descriptor by PFN](https://github.com/torvalds/linux/blob/v6.12/mm/compaction.c#L961-L964), even for pages with no user mapping.

</div>

Linux can read Word 2 (`page->mapping`) while the sandbox still owns the page. For a page outside the LRU lists, [`__PageMovable()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L703-L707) checks whether the two lowest bits equal [`0b10`](https://github.com/torvalds/linux/blob/v6.12/include/linux/page-flags.h#L666-L669).

Suppose Kernelet stores a counter in Word 2. When it reaches `6` (`0b110`), the page passes [Linux's initial test for migration candidates](https://github.com/torvalds/linux/blob/v6.12/mm/compaction.c#L1077-L1095). Clearing the counter just before returning the page would be too late.

**Observation 1.** Keeping Word 2 `NULL` throughout the grant leaves Words 0, 1, 3 and 4 for each [private data page](#what-can-an-alloc_pages-caller-reuse), provided Linux leaves those fields inactive. That gives Kernelet **32 bytes with bit 0 of Word 0 reserved**.

<details>
<summary>Which other Linux uses of the five words matter?</summary>

- **Word 2.** Even with both low bits clear, [`folio_mapping()`](https://github.com/torvalds/linux/blob/v6.12/mm/util.c#L844-L860) can return the value as a pointer. Linux's [network page pool](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L117-L127) also leaves this word as padding.
- **Words 0 and 1.** Linux must leave [`rcu_head`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L147-L149) inactive. Kernelet [clears the borrowed words before release](#returning-pages-to-linux) so Word 0 cannot match [`PP_SIGNATURE`](https://github.com/torvalds/linux/blob/v6.12/mm/page_alloc.c#L875-L877) with `CONFIG_PAGE_POOL` enabled.
- **Words 3 and 4.** The page must remain outside the LRU lists and independent of any compound page. Linux must leave `PG_private`, `PG_private_2`, `PG_swapcache`, `PG_hwpoison` and `PGTY_buddy` unset.

</details>

### Which word can a page table spare? {#how-struct-ptdesc-overlays-struct-page}

For a page table, Linux already uses the same bytes in `struct page` for [`struct ptdesc`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L437-L456). Words 0 and 1 can [link page-table roots](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L96-L101) or [hold a callback to free a PTE table](https://github.com/torvalds/linux/blob/v6.12/mm/pgtable-generic.c#L237-L254). Keeping [Word 2 `NULL`](#global-pfn-walkers-and-union-constraints) leaves Words 3 and 4 to consider.

<div class="background">

**Linux: page-table levels.** A four-level walk starts at the root (PGD) and descends through the PUD (L3) and PMD (L2) to the [PTE table (L1)](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#page-table-page-lifecycle-and-locks). Five-level paging adds a separate P4D between the PGD and PUD.

</div>

| Table | What Linux stores | Available word |
| --- | --- | --- |
| Root (PGD) | Word 3 holds [`pt_mm`](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L116-L144), a pointer to the owning address space. The [root lock](https://docs.kernel.org/6.12/mm/split_page_table_lock.html) lives in `mm_struct`. | **Word 4** (`+40`) |
| Separately allocated child (P4D, PUD, PMD or PTE) | Linux leaves Word 3 unused at each of these levels. With split locking, PMD and PTE tables use Word 4 for [a lock or a pointer to it](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L476-L483). | **Word 3** (`+32`) |

**Observation 2.** On the [configurations covered here](#how-linux-manages-physical-pages), Kernelet can borrow **one 8-byte word per table**. The physical page determines which word. With four levels, the [folded P4D shares the PGD page](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgtable.h#L1201-L1207). Writing to Word 3 there would overwrite `pt_mm`.

<details>
<summary>How Linux lays out the table descriptor</summary>

[`page_ptdesc()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L515-L517) changes the pointer type. Both pointers address the [same descriptor](#how-page-owners-reuse-the-same-metadata).

*Complete definition from Linux v6.12 [`include/linux/mm_types.h`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L457-L489).*

```c
struct ptdesc {
	unsigned long __page_flags;

	union {
		struct rcu_head pt_rcu_head;
		struct list_head pt_list;
		struct {
			unsigned long _pt_pad_1;
			pgtable_t pmd_huge_pte;
		};
	};
	unsigned long __page_mapping;

	union {
		pgoff_t pt_index;
		struct mm_struct *pt_mm;
		atomic_t pt_frag_refcount;
	};

	union {
		unsigned long _pt_pad_2;
#if ALLOC_SPLIT_PTLOCKS
		spinlock_t *ptl;
#else
		spinlock_t ptl;
#endif
	};
	unsigned int __page_type;
	atomic_t __page_refcount;
#ifdef CONFIG_MEMCG
	unsigned long pt_memcg_data;
#endif
};
```

</details>

<details>
<summary>Scope of the Linux v6.12 audit</summary>

With GCC 13.3, we checked both four-level builds from `linux/config.fragment` and `linux/runkl.config.fragment` and a five-level PTI variant of the first. In all three, `pgd_alloc()` stored `pt_mm` at `+32` and `pte_alloc_one()` accessed the lock or its pointer at `+40`.

Both original fragments used classic SPARSEMEM. After enabling `CONFIG_SPARSEMEM_VMEMMAP`, we confirmed that `pfn_to_page()` used `vmemmap_base + PFN × 64` in both builds and in a five-level PTI build with `CONFIG_DEBUG_SPINLOCK=y`. Concurrent reuse of these fields remains untested.

- **Roots.** Linux uses `pt_list` and `pt_mm` to synchronize kernel mappings with [four](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/init_64.c#L189-L210) or [five](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/init_64.c#L145-L165) paging levels. With [page-table isolation](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgalloc.h#L37-L46), both roots share Word 4 of the first page's descriptor. [Xen PV](https://github.com/torvalds/linux/blob/v6.12/arch/x86/xen/mmu_pv.c#L1401-L1413) uses Word 4 for its user PGD pointer and is excluded.
- **Child tables.** The [P4D](https://github.com/torvalds/linux/blob/v6.12/arch/x86/include/asm/pgalloc.h#L150-L166), [PUD](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L3135-L3149), [PMD](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L3052-L3073) and [PTE](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L2981-L2999) setup and [teardown paths](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/pgtable.c#L53-L91) leave Word 3 alone. Its [other fields](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L470-L474) serve [s390](https://github.com/torvalds/linux/blob/v6.12/arch/s390/mm/gmap.c#L2072-L2074) and [PowerPC](https://github.com/torvalds/linux/blob/v6.12/arch/powerpc/mm/pgtable-frag.c#L74-L90).
- **Other readers.** [Page diagnostics](https://github.com/torvalds/linux/blob/v6.12/mm/debug.c#L70-L80) can print Word 3 as a numeric index. The x86 [memory hot-remove path](https://github.com/torvalds/linux/blob/v6.12/arch/x86/mm/init_64.c#L988-L1004) uses that index only for reserved pages. This proposal covers ordinary, non-reserved user tables.

The word is available only after Linux constructs the table. Kernelet must [wait for all users to finish](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#removing-mappings-and-reclaiming-page-tables) and clear it before returning the page. Recheck field usage whenever the kernel version or configuration changes, even if the offsets stay the same.

</details>

### Can Linux count the sandbox's frame references? {#page-references-pins-and-driver-mappings}

Native OSTD [destroys the metadata and returns the page to the allocator](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L259-L275) when it drops the last `Frame` reference. Could vOSTD use Linux's `page->_refcount` to detect that moment?

Linux holds one reference for the [grant](../the-kernelet-abi.md#the-grant-and-the-direct-map). A [page-cache lookup](https://github.com/torvalds/linux/blob/v6.12/mm/filemap.c#L1802-L1819) can also [take a temporary reference](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L51-L54). If vOSTD added its own references to the same counter, two different situations would give the same result.

| Grant | Linux reader | vOSTD `Frame` references | `_refcount` |
| ---: | ---: | ---: | ---: |
| 1 | 0 | **1** | 2 |
| 1 | 1 | **0** | 2 |

**Observation 3.** vOSTD needs an **independent reference count** to know when to destroy a frame's metadata. Before [reusing the frame](#recycling-a-data-frame), it must also ensure that no previous user can still access the data through a mapping, a cached translation, a reference or a pin.

<details>
<summary>How can a page-cache lookup reach a page in the grant?</summary>

A reader finds a page in the cache. Before it takes a reference, Linux evicts the page and reallocates it to the sandbox. The reader can still increment the page's reference count with `folio_try_get()`. It then rechecks the cache entry with `xas_reload()`, discovers the change and drops the temporary reference.

```c
	if (!folio_try_get(folio))
		goto repeat;

	if (unlikely(folio != xas_reload(&xas))) {
		folio_put(folio);
		goto repeat;
	}
```

*Linux v6.12 [`filemap_get_entry()`](https://github.com/torvalds/linux/blob/v6.12/mm/filemap.c#L1839-L1858).*

If Linux [releases the grant](#returning-pages-to-linux) during this lookup, [the reader can hold the last Linux reference](https://github.com/torvalds/linux/blob/v6.12/mm/filemap.c#L1814-L1819). Its [`folio_put()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L1475-L1479) then [returns the page to Linux](https://github.com/torvalds/linux/blob/v6.12/mm/swap.c#L97-L113) without running a vOSTD destructor.

</details>

<details>
<summary>Why does frame reuse require a separate check?</summary>

Linux's network page pool uses [`pp_ref_count`](https://github.com/torvalds/linux/blob/v6.12/include/net/page_pool/helpers.h#L223-L230) to count references to page fragments. Even after the [last fragment returns](https://github.com/torvalds/linux/blob/v6.12/include/net/page_pool/helpers.h#L305-L324), the pool [checks for other Linux references](https://github.com/torvalds/linux/blob/v6.12/net/core/page_pool.c#L736-L748) before recycling the page.

A Linux caller that acquired a reference through [`get_user_pages()`](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L1381-L1397) can still access the page after the mapping disappears, until it releases the reference with [`put_page()`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L1540-L1551). Similarly, a device can continue accessing a page [pinned for DMA](https://docs.kernel.org/6.12/core-api/pin_user_pages.html) after the CPU mapping disappears. The driver must ensure that the device has stopped using the page before [releasing the pin](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm.h#L1553-L1562).

Linux also supports user mappings that do not hold a page reference. For an ordinary 4 KiB data page other than the shared zero page, [`vm_insert_page()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2219-L2231) [increments both `_refcount` and `_mapcount`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2053-L2061). [`remap_pfn_range()`](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2724-L2738) [installs a special PTE](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2552-L2567) and increments neither counter.

With `remap_pfn_range()`, the [page owner must keep the physical page alive](https://github.com/torvalds/linux/blob/v6.12/mm/memory.c#L2703-L2708) for as long as the mapping can be used.

On Linux v6.12 x86-64, a PTE with `_PAGE_SPECIAL` set and `_PAGE_DEVMAP` clear [stops `gup_fast()` before it acquires a reference or pin](https://github.com/torvalds/linux/blob/v6.12/mm/gup.c#L2916-L2931). The [companion proposal](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#reading-and-updating-entries) requires these flags on all tenant data mappings.

</details>

## Design challenges

### Design goals

1. <a id="physical-addresses"></a>**Contiguity.** Asterinas should be able to allocate a [64 KiB pipe buffer](#frameallocator) even when Linux grants scattered pages. For this buffer, [`Segment`](#segment) needs a contiguous `Paddr` range spanning 16 pages. The pipe needs a contiguous kernel virtual range to access the bytes.
2. **Stability.** Saved `Paddr` values and kernel pointers must still identify the same allocations after [restore](#checkpoint-and-restore). If Linux restores the contents of host page 100 to page 300, a saved [`Frame`](#frame) must now locate the data and metadata for page 300.
3. <a id="metadata-overhead"></a>**Metadata overhead.** Reserving a [64-byte `MetaSlot`](#physical-page-metadata) for every 4 KiB page costs 16 MiB per GiB. We want to reduce this cost by reusing the [space available in Linux's page descriptors](#global-pfn-walkers-and-union-constraints).

<a id="managing-physical-memory-across-two-kernels"></a>

### Soundness

vOSTD must [verify that each data frame belongs to the sandbox](#locating-page-metadata) before touching its descriptor and preserve every field and bit [Linux relies on](#what-can-an-alloc_pages-caller-reuse).

Within the grant, vOSTD may [recycle a frame](#recycling-a-data-frame) only after all previous users have lost access to it. Linux must be able to [reclaim the entire grant](#returning-pages-to-linux) even if a [forced shutdown](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#sandbox-shutdown) interrupts vOSTD during an allocation.

## Proposed change

Our design decouples Asterinas's physical memory view from Linux's host physical pages through three core mechanisms:

- **Contiguous, stable sandbox memory (`Sandbox Paddr = Host Kernel Vaddr`).** At startup, Linux reserves a contiguous range of kernel virtual addresses for the sandbox. vOSTD uses these addresses as sandbox `Paddr` values. Linux can map scattered host pages into this range [as needed](#on-demand-allocation) and replace them on [restore](#checkpoint-and-restore) while keeping the same addresses.
- **Lightweight metadata index (`MetaSlotDesc[]` + Linux `struct page`).** vOSTD replaces native OSTD's **64-byte `MetaSlot[]`** (16 MiB per GiB of 4 KiB pages) with an **8-byte `MetaSlotDesc[]`** (**2 MiB per GiB**) reserved at the start of the sandbox's memory. Once Linux supplies a backing page, its entry points to the page's Linux `struct page`, where vOSTD reuses available fields for [data-frame metadata](#data-frame-metadata) and draws any overflow storage from the grant itself. Because Linux's `vmemmap` maps `struct page` pointers linearly to host page frame numbers, the same `MetaSlotDesc[]` also translates sandbox pages to host physical addresses when building hardware page-table entries.
- **Clear ownership boundary between the two kernels.** Within the fixed grant, the kernel heap and tenant data share the same pages, vOSTD tracks frame references independently, and out-of-memory requests fail without falling back to the host heap. Linux accounts separately for the loaded image, [page tables](#page-table-metadata) and host bookkeeping, and retains ownership of all backing pages so it can reclaim the entire grant independently of Asterinas's allocator state.

<figure class="diagram" id="grant-layout">

[![Each sandbox physical address equals its host kernel virtual address. The 512 sandbox pages occupy scattered host physical pages. Page 0 holds the pointers to their Linux descriptors.](../../images/sandbox-memory-layout.png)](../../images/sandbox-memory-layout.png)

<figcaption><strong>Sandbox page 1.</strong> <code>Sandbox Paddr = Host Kernel Vaddr = base + 4 KiB</code><br>
<code>Host Paddr = 700 × 4 KiB</code> · <code>slot[1].page = &amp;vmemmap[700]</code></figcaption>
</figure>

**Stable frame references.** In [native OSTD](#frame), `Frame.ptr` points to a `MetaSlot`. In vOSTD, it points to a `MetaSlotDesc` at a fixed kernel virtual address. For sandbox page 1, `frame.ptr` stays equal to `&slot[1]` across [restore](#checkpoint-and-restore). If the host page changes, the endovisor updates `slot[1].page` before resuming the sandbox.

*Proposed vOSTD types. Only the frame metadata module sees the [private layout of `LinuxPage`](#data-frame-metadata).*

```rust
#[repr(transparent)]
struct MetaSlotDesc {
    page: UnsafeCell<*const LinuxPage>,
}

#[repr(transparent)]
pub struct Frame<M: AnyFrameMeta + ?Sized> {
    ptr: *const MetaSlotDesc,
    _marker: PhantomData<M>,
}
```

The endovisor initializes every slot before vOSTD can read it. For sandbox page 1 in the figure, `slot[1].page` points to `vmemmap[700]`. A [null pointer](https://doc.rust-lang.org/core/ptr/fn.null.html) (`NULL`) means Linux has yet to supply a host page.

| Aspect | Native OSTD | Proposed vOSTD |
| --- | --- | --- |
| Metadata index array | `MetaSlot[]` (**64 B** per page) | `MetaSlotDesc[]` (**8 B** per page) |
| `Frame<M>` handle | `*const MetaSlot` | `*const MetaSlotDesc` |
| Per-page metadata storage | Inline in `MetaSlot` | Reused in Linux `struct page` (plus external slots when needed) |
| Fixed array overhead (4 KiB pages) | **16 MiB** per GiB | **2 MiB** per GiB (reserved from the grant) |

### Setting up sandbox physical memory

Linux reserves the entire sandbox range at `base`. For each sandbox page `i` that Linux supplies, it maps the host page at `base + i × 4096`.

Each `MetaSlotDesc` occupies 8 bytes, so one 4 KiB page holds descriptors for 512 pages. In a sandbox with `N` pages, the array occupies the first `ceil(N / 512)` pages. vOSTD gives the remaining range to `FrameAllocator`, excluding any pages already in use at boot.

The endovisor maps the array pages first and records their own `struct page` pointers in the array. It uses this array to [reclaim the pages](#returning-pages-to-linux), and vOSTD reads it to [locate frame metadata](#locating-page-metadata) and [build page-table entries](#translating-addresses-for-hardware-mappings). This single array replaces the [prototype's `grant_pages[]`](../the-kernelet-abi.md#the-grant-and-the-direct-map).

Only the endovisor writes the array. It maps the array read-only for the sandbox and passes `base` and `nr_pages` to vOSTD at startup. vOSTD can still update the [borrowed fields](#data-frame-metadata) in the Linux descriptors that the pointers identify.

[`UnsafeCell`](https://doc.rust-lang.org/core/cell/struct.UnsafeCell.html) allows the endovisor to update the pointer but provides no synchronization. During [on-demand allocation](#on-demand-allocation), the endovisor must exclude concurrent reads of the slot while updating it or synchronize with vOSTD through atomic accesses on both sides.

The mappings stay in place as frames change hands. A multi-page allocation still needs consecutive free pages in the sandbox range. A load or store needs only the CPU's ordinary address translation. Physical contiguity here is a property of the sandbox's memory. It supplies no guarantee for DMA or any interface requiring contiguous host pages. Such requests remain unsupported.

### On-demand allocation

With a 1 GiB sandbox, Linux can reserve the full address range at startup and initially map just the 2 MiB descriptor array and the pages needed for boot. `FrameAllocator` can manage the entire remaining range even when most entries in the array are `NULL`.

**Only the head of a free block needs a host page.** For example, the [buddy allocator](#buddy-free-lists) tracks pages 8–15 with one `UniqueFrame` on page 8. Pages 9–15 can remain unmapped. [Splitting the block in half](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/chunk.rs#L205-L225) makes page 12 a new head, so only page 12 may need another host page.

**When does vOSTD ask Linux for a page?** Before claiming a page for a new `Frame` or `UniqueFrame`, vOSTD checks `slot[i].page`. If it is `NULL`, the endovisor allocates and maps a host page at vOSTD's request and records its `struct page` pointer. vOSTD needs that descriptor to store the [reference count and metadata](#data-frame-metadata). A [`Segment`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/segment.rs#L119-L131) requires this check for every page.

The mapping must be ready before the first access, including [zeroing the page](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L54-L67), and remain valid while the frame is live. This lets vOSTD request memory explicitly without a kernel page-fault hook for the sandbox range.

### Translating addresses for hardware mappings

**Creating a mapping.** The [fault handler](#frame) calls `cursor.map(frame, map_prop)`. For [sandbox page 1](#proposed-change), `frame.paddr()` returns `base + 4 KiB`, but the hardware PTE must name host page 700. vOSTD follows `frame.ptr` to `slot[1]` and derives the host physical address from [the position of `slot[1].page` in `vmemmap`](#locating-physical-page-metadata).

*Proposed vOSTD pseudocode for a 4 KiB mapping.*

```rust
let host_paddr: HostPaddr = frame.slot().host_paddr(); // 700 × 4 KiB
let pte = make_pte(host_paddr, map_prop);
```

**Changing permissions.** Like [OSTD's `Entry::protect()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/page_table/node/entry.rs#L53-L74), `protect_next()` reads the address and attributes from the existing PTE. It [writes back the same address with the updated attributes](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#reading-and-updating-entries). Making the mapping read-only keeps host page 700 in the PTE, so vOSTD can skip the descriptor lookup.

**Recovering a frame.** During [`fork()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/vm/vmar/vmar_impls/fork.rs#L92-L106), Asterinas calls `query()` on the parent's mapping so it can map the same frame into the child. To return a [`FrameRef`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/vm_space.rs#L596-L604), [native OSTD](#frame) uses the page number in the PTE as the slot index. In our example, host page number 700 locates `vmemmap[700]`, but vOSTD needs the sandbox slot `&slot[1]`.

We store a back pointer in the Linux descriptor so vOSTD can follow the mapping in either direction.

| Operation | Pointer to follow |
| --- | --- |
| `map()` | `slot[1].page` points to `vmemmap[700]`. |
| `query()` and `unmap()` | `vmemmap[700].back_ptr` points to `slot[1]`. |

[`CursorMut::map()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/vm_space.rs#L373-L377) accepts only untyped frames (`UFrame`). Since Linux manages kernel mappings, vOSTD reserves [8 bytes for the back pointer](#data-frame-metadata) only in untyped frames. It initializes the pointer when it creates the frame, before the first mapping.

### Storing frame metadata

The metadata vOSTD needs to store depends on who manages the page's lifetime.

- **[Data frames](#data-frame-metadata).** vOSTD allocates and [recycles individual frames](#recycling-a-data-frame) within the sandbox's memory. It retains all four fields of OSTD's `MetaSlot`.
- **[Page-table pages](#page-table-metadata).** Linux allocates and reclaims these pages. vOSTD retains only the node metadata needed for page-table traversal and locking.

On the [audited x86-64 hosts](#how-linux-manages-physical-pages), vOSTD can reuse [**32 bytes per data frame**](#global-pfn-walkers-and-union-constraints) and [**8 bytes per page-table page**](#how-struct-ptdesc-overlays-struct-page) in Linux's page descriptors. The proposed data-frame layout keeps [bit 0 of Word 0 clear](#data-frame-metadata) as Linux requires.

| Field | Native OSTD | vOSTD typed frame | vOSTD untyped frame | vOSTD page table |
| --- | ---: | ---: | ---: | ---: |
| `storage` (inline) | 40 B | 16 B | 8 B | 8 B |
| `ref_count` | 8 B | 4 B | 4 B | — |
| [`vtable_ptr`](#data-frame-metadata) | 8 B | 8 B (bit 1 = 0) | 8 B (bit 1 = 1) | — |
| `in_list` | 8 B | 4 B | 4 B | — |
| [`back_ptr`](#translating-addresses-for-hardware-mappings) | — | — | 8 B | — |
| **Total** | **64 B** | **32 B** | **32 B** | **8 B** |

**Which metadata fits inline?** The back pointer leaves 8 bytes for an untyped frame's metadata. Anonymous pages use `()`, and [`CachePageMeta`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/kernel/core/src/vm/page_cache/cache_page.rs#L69-L107) fits in those 8 bytes. Typed frames have 16 bytes, but two allocator metadata types exceed that limit.

| Allocator | Metadata type | Native size on x86-64 | Purpose |
| --- | --- | ---: | --- |
| [`FrameAllocator`](#buddy-free-lists) | `Link<FreeHeadMeta>` | 24 B | Track a free block in a buddy free list |
| [`HeapAllocator`](#external-frame-metadata) | `Link<SlabMeta<N>>` | 32 B | Track a slab page and its available slots |

Compile-time checks with the pinned Rust toolchain for `x86_64-unknown-none` confirmed these sizes for native OSTD, including all nine slab sizes from 8 to 2,048 bytes. A native `Link` with a zero-sized payload occupies 16 bytes. The proposed vOSTD links still need verification.

For larger values, vOSTD could store a pointer in `struct page` and allocate the metadata separately. Where can it allocate that memory before the heap is available?

Allocating these metadata values from the heap would introduce two circular dependencies.

- **`FrameAllocator`** needs metadata to manage free blocks before it can supply the heap with its first page.
- **`HeapAllocator`** needs metadata whenever it creates a new slab. Allocating that metadata from the heap may itself require creating another slab.

We propose two changes to eliminate these circular dependencies.

- **[`FrameAllocator`](#buddy-free-lists).** Reduce each free block's metadata from 24 to 16 bytes so it fits directly in the first page's `struct page`.
- **[Heap slab metadata](#external-frame-metadata).** Use vOSTD's private `FrameMetaAllocator` to store slab metadata in dedicated `Slab<32>` pages obtained directly from `FrameAllocator`. Following [Matthew Wilcox's memdesc proposal for Linux](https://kernelnewbies.org/MatthewWilcox/Memdescs), each 4 KiB page reserves its first slot for its own metadata, leaving 127 slots for other pages.

### Locating page metadata

OSTD needs to locate a page's metadata in two common situations.

- **Given a `Frame`.** `meta()` reads the metadata value. [`clone()` and `drop()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L247-L271) update the page's reference count.
- **Given a `Paddr`.** When `FrameAllocator` returns a page address, [`Frame::from_unused()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L54-L59) needs the corresponding slot to [atomically claim the unused page and then initialize its metadata](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L233-L263).

In vOSTD, both paths lead to a `MetaSlotDesc`. A `Frame` already points to its slot. Given only a `Paddr`, vOSTD must first compute the slot's index.

**Starting from a `Frame`.** vOSTD can keep OSTD's `Frame::meta()` implementation unchanged because the slot locates the value.

*Native [`Frame::meta()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/mod.rs#L128-L132) in `../ostd/src/mm/frame/mod.rs`.*

```rust
/// Gets the metadata of this page.
pub fn meta(&self) -> &M {
    // SAFETY: The type is tracked by the type system.
    unsafe { &*self.slot().as_meta_ptr::<M>() }
}
```

In vOSTD, `self.slot()` returns the frame's `MetaSlotDesc`. Its `as_meta_ptr::<M>()` method follows `page` to the Linux descriptor and returns [the address of the inline value or the pointer to an external record](#data-frame-metadata).

**Starting from a `Paddr`.** vOSTD adapts [`get_slot()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L209-L223) to reject misaligned addresses, addresses outside the sandbox and addresses in the [pages reserved for the array](#setting-up-sandbox-physical-memory). For a valid address, the page offset from `base` gives the slot index.

*Proposed lookup in pseudocode. The slot slice covers the entire grant.*

```rust
fn get_slot(&self, pa: Paddr) -> Result<&MetaSlotDesc, GetFrameError> {
    if !pa.is_multiple_of(PAGE_SIZE) {
        return Err(GetFrameError::NotAligned);
    }
    let offset = pa.checked_sub(self.base).ok_or(GetFrameError::OutOfBound)?;
    let i = offset / PAGE_SIZE;
    if i < self.reserved_pages {
        return Err(GetFrameError::OutOfBound);
    }
    self.slots.get(i).ok_or(GetFrameError::OutOfBound)
}
```

### Data-frame metadata

Native OSTD's `vtable_ptr`, `ref_count` and `in_list` together occupy 24 bytes. Keeping their original sizes would leave only 8 of the [32 bytes available in `struct page`](#global-pfn-walkers-and-union-constraints) for `storage`.

The [buddy allocator](#buddy-free-lists) needs 16 bytes for the `prev` and `next` links in each free block's list node. We therefore reduce `ref_count` and `in_list` from `AtomicU64` to `AtomicU32`. Both fields now fit in Word 1, leaving Words 3 and 4 for the 16-byte `storage` field.

*Proposed vOSTD layout on x86-64. Offsets are in bytes from the start of Linux's `struct page`.*

```rust
#[repr(transparent)]
struct TaggedVtablePtr(*const ());

#[repr(C)]
struct LinuxPage {
    _flags: UnsafeCell<MaybeUninit<u64>>,                  // +0   Linux flags
    vtable_ptr: UnsafeCell<MaybeUninit<TaggedVtablePtr>>,  // +8   Word 0
    ref_count: AtomicU32,                                  // +16  Word 1, low half
    in_list: AtomicU32,                                    // +20  Word 1, high half
    _mapping: UnsafeCell<MaybeUninit<u64>>,                // +24  Word 2, Linux mapping
    storage: UnsafeCell<[MaybeUninit<u8>; 16]>,            // +32  Words 3 and 4
    _reserved: UnsafeCell<[MaybeUninit<u8>; 16]>,          // +48  Linux fields
}
```

Compile-time checks for `x86_64-unknown-none` confirmed all seven offsets, an 8-byte `TaggedVtablePtr` and a 64-byte `LinuxPage` with 8-byte alignment. The endovisor must also check that `storage` at `+32` is 16-byte aligned on the host.

Linux and vOSTD share each `struct page`. Even when vOSTD holds a `UniqueFrame<M>`, Linux may concurrently access its own fields. vOSTD must therefore restrict mutable references to the [fields it controls](#global-pfn-walkers-and-union-constraints) and never create an `&mut LinuxPage`.

**How does vOSTD find the metadata?** Consider a 12-byte value. It fits inside a typed frame's descriptor. An untyped frame needs Word 4 for the [back pointer](#translating-addresses-for-hardware-mappings), so the same amount of data needs an external slot. A `Frame<dyn AnyFrameMeta>` must know which layout to use before it can read the value.

When initializing or replacing metadata, vOSTD records [`meta.is_untyped()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/untyped.rs#L42-L67) in bit 1 of the vtable pointer. This keeps Word 0 at 8 bytes.

| Word 0 | Meaning |
| --- | --- |
| Bit 0 | Always zero. Linux [checks this bit in `PageTail()`](#global-pfn-walkers-and-union-constraints). |
| Bit 1 | `0` for a typed frame, `1` for an untyped frame. |
| Bits 2–63 | Unchanged bits of the vtable address. |

`TaggedVtablePtr::new()` requires the original vtable address to be a multiple of 4 so both low bits are free. It checks this before encoding the tag. `is_untyped()` reads bit 1 directly. `vtable()` clears it before reconstructing Rust's [`DynMetadata`](https://doc.rust-lang.org/core/ptr/struct.DynMetadata.html).

The wrapper uses [`map_addr()`](https://doc.rust-lang.org/core/primitive.pointer.html#method.map_addr) to preserve pointer provenance. Conversion between `DynMetadata` and a raw pointer depends on the pinned compiler's representation. A standalone x86-64 Linux test recovered the original vtable pointer, size and type with both tags for `dyn Any` values of 0, 8, 12, 16 and 32 bytes. The kernel's `dyn AnyFrameMeta` path remains untested.

**Choosing storage.** The tag selects the row below. The [metadata size from the decoded vtable](https://doc.rust-lang.org/core/ptr/struct.DynMetadata.html#method.size_of) determines whether the value fits inline.

| Frame | Inline storage | Pointer to an [external slot](#external-frame-metadata) if needed |
| --- | --- | --- |
| Typed | Words 3–4, up to 16 B | Word 4 |
| Untyped | Word 3, up to 8 B | Word 3 |

Zero-sized metadata such as `()` needs only a non-null, suitably aligned pointer when accessed.

**Reference counts.** Linux v6.12 uses a [signed 32-bit `atomic_t`](https://github.com/torvalds/linux/blob/v6.12/include/linux/types.h#L175-L177) for [`page->_refcount`](https://github.com/torvalds/linux/blob/v6.12/include/linux/mm_types.h#L181). vOSTD tracks [its own references](#page-references-pins-and-driver-mappings) in an unsigned `AtomicU32`. It limits each frame to 2,147,483,647 simultaneous shared references and retains [OSTD's overflow check](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/meta.rs#L308-L319).

**List IDs.** Each list [receives an ID on first use](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L201-L219) and keeps it as frames enter and leave. With 32-bit IDs and OSTD's overflow check, vOSTD can issue 2,147,483,646 distinct IDs over the sandbox's lifetime.

On a sandbox with 256 CPUs, the proposed allocators need at most **4,669 IDs**. The [buddy allocator](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/pools/mod.rs#L24-L52) has 32 global lists and 18 per CPU. The [nine heap slab caches](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/heap-allocator/src/allocator.rs#L101-L109) each have [three lists](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/heap-allocator/src/slab_cache.rs#L25-L27). The private [`FrameMetaAllocator`](#external-frame-metadata) adds two more lists.

<details>
<summary>Reserved values and limits for the two 32-bit fields</summary>

| Field | Meaning | Native OSTD | Proposed vOSTD |
| --- | --- | --- | --- |
| `ref_count` | Field type | `AtomicU64` | `AtomicU32` |
| `ref_count` | Unused frame | `u64::MAX` | `u32::MAX` |
| `ref_count` | Exclusive ownership | `u64::MAX - 1` | `u32::MAX - 1` |
| `ref_count` | Initialization or destruction in progress | `0` | `0` |
| `ref_count` | Maximum shared references per frame | `i64::MAX as u64` | `i32::MAX as u32` |
| `in_list` | Field type | `AtomicU64` | `AtomicU32` |
| `in_list` | Frame outside any list | `0` | `0` |
| `in_list` | List ID type | `u64` | `u32` |
| `in_list` | First ID rejected by `lazy_get_id()` | `i64::MAX as u64` | `i32::MAX as u32` |

When the last shared reference drops, `ref_count` reaches zero. vOSTD marks the frame unused only after destroying its metadata.

`lazy_get_id()` assigns a unique nonzero ID on first use of each list. It must stop at the new limit before the counter wraps. Reusing a live ID could make the buddy allocator accept a block from a different free list and merge blocks of different orders.

</details>

### Allocating metadata without the heap

Both allocators can obtain the storage they need before the heap is available.

1. **[`FrameAllocator`](#buddy-free-lists)** stores each free block's list node in the `struct page` of the block's first page. This lets it supply physical pages without allocating any additional storage.
2. **[`HeapAllocator`](#external-frame-metadata)** gets each ordinary slab page from `FrameAllocator`. vOSTD stores that slab's metadata in one slot on a dedicated `Slab<32>` page.

To create a dedicated `Slab<32>`, vOSTD takes a 4 KiB page directly from `FrameAllocator` and writes the slab's own metadata into the first 32 bytes. The remaining 127 slots can hold metadata for other frames. Creating this slab therefore requires no heap allocation.

#### Buddy free lists

Asterinas's `FrameAllocator` uses a buddy allocator to manage free memory. Each free block of order `i` contains `2^i` contiguous pages aligned to the block size. Each pool keeps one doubly linked list, `lists[i]`, for each order.

```mermaid
flowchart LR
    L2["lists[2] · 4 pages"] --> A["A · pages 4–7"]
    L3["lists[3] · 8 pages"] --> B["B · pages 8–15"]
    B <--> C["C · pages 32–39"]
    L4["lists[4] · 16 pages"] --> D["D · pages 64–79"]
```

In this [sandbox](#proposed-change), page numbers count from `base`. Blocks B and C each contain eight pages, so both belong to `lists[3]`.

**Where are the list nodes stored?** Native Asterinas stores one `Link<FreeHeadMeta>` in the `MetaSlot.storage` of each free block's first page. In the diagram, page 8's slot holds B's node and page 32's slot holds C's node.

*Simplified native definitions in `../osdk/deps/frame-allocator/src/chunk.rs` and `../ostd/src/mm/frame/linked_list.rs`.*

```rust
struct FreeHeadMeta {
    order: BuddyOrder,
}

struct Link<M> {
    next: Option<NonNull<Link<M>>>,
    prev: Option<NonNull<Link<M>>>,
    meta: M,
}
```

Each node holds two pointers and the block's order, totaling 24 bytes on x86-64. Before B is allocated, the two nodes contain the following values.

| Node field | Size | B (page 8) | C (page 32) |
| --- | ---: | --- | --- |
| `Link.prev` | 8 B | `None` | B's node |
| `Link.next` | 8 B | C's node | `None` |
| `FreeHeadMeta.order` | 8 B | 3 | 3 |

*Native insertion of B before C, in pseudocode. `UniqueFrame::from_unused()` writes the node into page 8's existing `MetaSlot` without allocating heap memory.*

```rust
let node = Link::new(FreeHeadMeta { order: 3 });
let head = UniqueFrame::from_unused(base + 8 * PAGE_SIZE, node).unwrap();
lists[3].push_front(head);
```

**Checking free pages.** With [on-demand allocation](#on-demand-allocation), a `NULL` entry means the page cannot be a list node. `cursor_mut_at()` returns `None`, and [the allocator's debug check](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/chunk.rs#L159-L173) gets `GetFrameError::Unused` from `Frame::from_in_use()`. Neither check allocates a page. The [per-CPU cache](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/osdk/deps/frame-allocator/src/cache.rs#L24-L31) can also hold an address without a host page.

**Why can we remove `order` from the node?** Every block in `lists[i]` has order `i`. When the allocator removes B from `lists[3]`, it knows B has order 3 even if the caller requested a smaller block. Native Asterinas already checks that the stored order matches the index of the list that supplied the block (`non_empty`).

*Excerpt from native `BuddySet::alloc_chunk()` in `../osdk/deps/frame-allocator/src/set.rs`.*

```rust
let head = self.lists[non_empty].pop_front().unwrap();
debug_assert_eq!(head.meta().order(), non_empty as BuddyOrder);
```

While the block is off the list, the allocator needs its order to split it or find its buddy. We propose to keep the order alongside the head page in a temporary `FreeChunk`. The list index supplies the initial order for a block taken from a list. For newly returned memory, `split_to_chunks()` supplies each block's order.

*Proposed types and removal from `lists[i]`, in pseudocode.*

```rust
struct FreeHeadMeta;
struct FreeChunk {
    head: UniqueFrame<Link<FreeHeadMeta>>,
    order: BuddyOrder,
}

let head = self.lists[i].pop_front().unwrap();
let chunk = FreeChunk { head, order: i };
```

Splitting or merging updates `FreeChunk.order`. When the allocator puts the block back into `lists[chunk.order]`, the list index again records its order. This makes `FreeHeadMeta` zero-sized and shrinks `Link<FreeHeadMeta>` from 24 to [16 bytes](#data-frame-metadata), just enough for two [pointers to neighboring frames' descriptors](#finding-a-frame-from-a-list).

**How does OSTD know which list a block belongs to?** Each free list has its own `list_id`. OSTD [assigns a unique, nonzero ID the first time the list needs one](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L201-L218). Inserting a block copies that ID into the head page's `in_list` field. Removing the block resets `in_list` to zero.

Suppose OSTD assigns ID 17 to this pool's `lists[3]`. The index 3 tells us the size of each block (eight pages). The ID 17 identifies this particular list. While B and C are both on it, pages 8 and 32 both have `in_list = 17`. When the allocator removes B, page 8's `in_list` becomes 0 and page 32's stays 17.

**Finding a free buddy.** Suppose pages 40–47 return to this pool as a block of order 3. Before inserting the block into any list, the allocator checks whether it can merge with the block starting at page `40 XOR 8 = 32`. It calls `cursor_mut_at()` on `lists[3]` to compare page 32's `in_list` with that list's ID.

*Membership check in native OSTD's `cursor_mut_at()` in `../ostd/src/mm/frame/linked_list.rs`.*

```rust
let contains = slot.in_list.load(Ordering::Relaxed) == self.lazy_get_id();
```

Page 32's `in_list` matches the list's ID, 17. Since only free blocks of order 3 belong to `lists[3]`, the allocator can merge C with pages 40–47 without reading an `order` field from C's node.

**Tracking the order across merges.** Each merge doubles the block size and increments `FreeChunk.order`. Here, merging C with pages 40–47 produces an order-4 block spanning pages 32–47. If no further merge is possible, the allocator inserts it into `lists[4]`.

*Proposed merge loop in `../osdk/deps/frame-allocator/src/set.rs`, in pseudocode.*

```rust
while let Some(buddy) = remove_free_buddy(&chunk) {
    chunk = chunk.merge_free(buddy); // Increment the order.
}
lists[chunk.order].push_front(chunk.head);
```

#### External frame metadata

**How does Asterinas manage a slab?** A `Slab<512>` divides a 4 KiB page into eight 512-byte slots. Each free slot stores a pointer to the next free slot. `SlabMeta` tracks the head of this list in `free_list` and the number of slots currently off the list in `nr_allocated`.

*Native `SlabMeta` in `../ostd/src/mm/heap/slab.rs`, with comments and attributes omitted.*

```rust
pub struct SlabMeta<const SLOT_SIZE: usize> {
    free_list: SlabSlotList<SLOT_SIZE>,
    nr_allocated: u16,
}
```

**How does Asterinas manage multiple slabs?** For each slot size, `HeapAllocator` maintains a `SlabCache` with three doubly linked lists. Each slab's `nr_allocated` count determines which list it belongs to.

*Native `SlabCache` in `../osdk/deps/heap-allocator/src/slab_cache.rs`.*

```rust
pub(crate) struct SlabCache<const SLOT_SIZE: usize> {
    empty: LinkedList<SlabMeta<SLOT_SIZE>>,
    partial: LinkedList<SlabMeta<SLOT_SIZE>>,
    full: LinkedList<SlabMeta<SLOT_SIZE>>,
}
```

For example, each slab in `SlabCache<512>` has eight slots.

| List | `nr_allocated` | Slots left on the slab's free list |
| --- | ---: | ---: |
| `empty` | 0 | 8 |
| `partial` | 1–7 | `8 - nr_allocated` |
| `full` | 8 | 0 |

To allocate a slot, `SlabCache` first looks for a slab on `partial`, then on `empty`. If both lists are empty, it allocates a new slab.

**Why does each slab need 32 bytes of metadata?** `SlabMeta` tracks the free slots within a slab. `Link` connects the slab to its neighbors on the same `SlabCache` list.

*Native `Slab` definition in `../ostd/src/mm/heap/slab.rs`.*

```rust
pub type Slab<const SLOT_SIZE: usize> = UniqueFrame<Link<SlabMeta<SLOT_SIZE>>>;
```

On x86-64, `SlabMeta<N>` occupies 16 bytes and the two pointers in `Link` occupy another 16 bytes.

| Part of native `Link<SlabMeta<N>>` | Purpose | Size on x86-64 |
| --- | --- | ---: |
| `SlabMeta.free_list` | Points to the first free slot in this slab | 8 B |
| `SlabMeta.nr_allocated` | Counts slots currently off the free list | 2 B |
| Padding in `SlabMeta` | Keeps the structure size a multiple of its alignment | 6 B |
| `Link.next` | Points to the next slab's list node | 8 B |
| `Link.prev` | Points to the previous slab's list node | 8 B |
| **Total per slab** | | **32 B** |

Each slab needs one 32-byte record regardless of its slot size. Only [16 bytes in `struct page`](#data-frame-metadata) are available for type-specific metadata.

**Where do we store slab metadata?** We propose to reuse Asterinas's `Slab<32>` to store 32-byte metadata records.

Creating the first `Slab<32>` for metadata also requires a 32-byte record. To break this circular dependency, each dedicated slab stores its own metadata in slot 0 of its 4 KiB page. The remaining 127 slots hold metadata for other frames.

| Slots | Total size | Contents |
| --- | ---: | --- |
| 0 | 32 B | The slab's own `Link<SlabMeta<32>>` |
| 1–127 | 4,064 B | One 32-byte record per other frame |

If a future metadata type needs more than 32 bytes, we can extend `FrameMetaAllocator` with slabs whose slots meet that type's size and alignment requirements.

<figure class="diagram" id="slab-metadata-layout">

[![Each frame points to a MetaSlotDesc, which points to its LinuxPage. A stores CachePageMeta inline. B and C point to slots 0 and 1 on B.](../../images/slab-metadata-layout.png)](../../images/slab-metadata-layout.png)

<figcaption>Follow the blue arrows to find each frame's metadata. A's metadata fits in its Linux descriptor. B stores its own metadata in slot 0 and C's in slot 1. All eight slots on C remain available for heap objects.</figcaption>
</figure>

**Claiming a page before choosing storage.** Native [`alloc_frame_with()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/allocator.rs#L53-L68) obtains a physical address and calls `Frame::from_unused()` to initialize the frame. In vOSTD, we split these steps so that B and C can claim pages the same way but store their metadata in different places.

The private helper `claim_unused_frame() -> Result<UninitFrame>` obtains an address from `FrameAllocator`, [requests a host page if needed](#on-demand-allocation) and atomically changes the vOSTD reference count from unused to zero. The returned `UninitFrame` owns the page during initialization. If initialization fails, vOSTD releases any reserved slot and drops the `UninitFrame` to mark the page unused and return it to `FrameAllocator`.

If a segment runs out of metadata slots during allocation, vOSTD also drops the frames already initialized for that request before returning `Error::NoMemory`.

**Ordinary frames (A and C).** Callers keep using `alloc_frame_with()`. A's `CachePageMeta` fits in the descriptor. C's `Link<SlabMeta<512>>` needs a 32-byte slot from vOSTD's private `FrameMetaAllocator`.

*Proposed vOSTD allocation path for metadata up to 32 bytes, in pseudocode.*

```rust
fn alloc_frame_with<M: AnyFrameMeta>(&self, meta: M) -> Result<Frame<M>> {
    const { assert!(size_of::<M>() <= 32) };
    let frame = claim_unused_frame()?;
    if self.zeroed {
        frame.zero();
    }
    let inline_limit = if meta.is_untyped() { 8 } else { 16 };
    if size_of::<M>() <= inline_limit {
        frame.init_inline(meta)
    } else {
        frame.init_external(meta, FRAME_META_ALLOCATOR.alloc()?)
    }
}
```

**Creating the first metadata slab (B).** When C needs a slot and none is available, `FrameMetaAllocator` calls `Slab::<32>::new_for_metadata()`. This private constructor puts B's own metadata at the start of B, so it never asks the allocator for another slot.

*Proposed vOSTD constructor in pseudocode.*

```rust
fn new_for_metadata() -> Result<Slab<32>> {
    let frame = claim_unused_frame()?;
    let meta = Link::new(SlabMeta {
        free_list: SlabSlotList::new(),
        nr_allocated: 0,
        capacity: 127,
    });
    let mut slab = frame.init_at_page_start(meta)?;
    slab.init_free_slots(1..128);
    Ok(slab)
}
```

All three methods consume `UninitFrame`. Before publishing the frame, `write_meta()` stores the metadata and the [tagged vtable pointer](#data-frame-metadata). For A, it sets bit 1 and writes the back pointer in Word 4. For B and C, it clears bit 1 and writes the slot address in Word 4.

B starts as a `UniqueFrame`. For C, [`Slab::new()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/heap/slab.rs#L96-L103) converts the returned `Frame` into a `UniqueFrame` as usual.

<details>
<summary>Why the two kinds of Slab&lt;32&gt; have different capacities</summary>

An ordinary `Slab<32>` has 128 usable slots. B has 127 because slot 0 never enters its free list or its allocation count. Native `SlabMeta::capacity()` computes `PAGE_SIZE / SLOT_SIZE`, which would report 128 for both. We propose to store the usable capacity in a `u16` using two of the six padding bytes in `SlabMeta`. This keeps the record at 32 bytes.

</details>

**Managing dedicated slabs.** vOSTD reuses OSTD's `Slab` and `LinkedList` internally. The heap keeps its existing `SlabCache` and its three lists.

*Proposed private vOSTD type.*

```rust
struct FrameMetaAllocator {
    partial: LinkedList<SlabMeta<32>>,
    full: LinkedList<SlabMeta<32>>,
}
```

- **Allocate.** Take a slot from a slab on `partial` or create a slab if the list is empty. When all 127 usable slots are occupied, move the slab to `full` so the allocator retains ownership of the page.
- **Release.** C keeps its record even on the heap's `empty` list. When the heap releases C, vOSTD destroys the record and rounds its address down to find B. Returning a slot to a full slab moves it to `partial`. The last return unlinks B and releases its page to `FrameAllocator`. Only slots 1–127 can be returned individually.

vOSTD borrows individual slots on B. A mutable reference to the whole page would overlap other frames' live metadata.

#### Finding a frame from a list

Suppose the heap calls `partial.pop_front()` and [page C](#external-frame-metadata) is first in the list. The caller expects a `UniqueFrame` for C. How does the list know which frame to return?

**Native OSTD.** Each [link points directly to its neighbors' `Link<M>` nodes](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L417-L421). Each node starts at its frame's `MetaSlot` address. [`take_current()`](https://github.com/asterinas/asterinas/blob/7f10233479e2731f9af493c7b20ba8eff142b880/ostd/src/mm/frame/linked_list.rs#L283-L291) uses the node's position in the slot array to recover the frame's physical address.

**Why that assumption breaks in vOSTD.** C's node lives in slot 1 on B. Its address tells us where B stores the record, but gives us no index for C in `MetaSlotDesc[]`. Even an inline [buddy list node](#buddy-free-lists) can move when [restore](#checkpoint-and-restore) replaces its host page and Linux descriptor.

**Proposed change.** We let `next` and `prev` point to each neighbor's [stable `MetaSlotDesc`](#proposed-change), just as a frame handle does. The list's `front` and `back` and the cursor's `current` use the same pointer type.

```rust
pub struct Link<M> {
    next: Option<NonNull<MetaSlotDesc>>,
    prev: Option<NonNull<MetaSlotDesc>>,
    meta: M,
}
```

The cursor now points to `slot[C]`. To unlink C, it [follows `slot[C].page`](#locating-page-metadata) and reads Word 4 to reach C's node on B. It updates the neighbors, clears C's `in_list` and returns C to the caller. The record stays on B.

**What changes for the list?** Each link still takes 8 bytes on x86-64, but a cursor must now look up the Linux descriptor to access a node. External nodes require one more pointer read. A `MetaSlotDesc` pointer also loses the type information in `NonNull<Link<M>>`.

To preserve the public API, `push_front()` must still transfer a `UniqueFrame<Link<M>>` to the list. The list must keep that frame alive and access its node only as `Link<M>` until `pop_front()` or another removal returns the frame. Dropping the list releases all remaining frames.

### Recycling a data frame

When the last reference goes away, `drop_meta_in_place()` [decodes Word 0](#data-frame-metadata) to locate the value and recover its vtable. It calls `on_drop()` and then `drop_in_place()`. **Only metadata stored on another page requires a separate slot return.**

| [Frame](#external-frame-metadata) | Where its metadata lives | What happens after destruction |
| --- | --- | --- |
| A | Inline in Word 3 (up to 8 bytes) | No slot to return. |
| B | Slot 0 at the start of B itself | Slot 0 stays with B. |
| C | Slot 1 on B | Return slot 1 to `FrameMetaAllocator`. |

Once cleanup is complete and [previous users can no longer access the frame](#page-references-pins-and-driver-mappings), vOSTD marks it unused and returns it to `FrameAllocator`. Linux keeps its reference until [the sandbox releases the grant](#returning-pages-to-linux).

### Page-table metadata

Linux allocates and [reclaims page-table pages](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#node-locking-and-table-reuse). These pages never enter vOSTD's frame lists or use its generic `Frame` destructor. vOSTD can therefore omit `ref_count`, `in_list` and `vtable_ptr`, keeping only the state a cursor needs to walk and lock each table.

*Proposed vOSTD layout, adapted from `../ostd/src/mm/page_table/node/mod.rs`.*

```rust
#[repr(C, align(8))]
pub(crate) struct PageTablePageMeta<C: PageTableConfig> {
    nr_children: SyncUnsafeCell<u16>, // Live entries in this table.
    stray: SyncUnsafeCell<bool>,      // Detached from its parent.
    level: PagingLevel,               // L1 holds leaf PTEs.
    lock: AtomicU8,                   // Node lock.
    reserved: [u8; 3],
    _phantom: PhantomData<C>,
}
```

The four fields use 5 bytes. With 3 reserved bytes, the node fits in [one word of `struct ptdesc`](#how-struct-ptdesc-overlays-struct-page) on the audited Linux v6.12 x86-64 hosts.

- **PGD root, including a folded P4D.** Use Word 4 (`+40`). With [PTI](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#creating-and-activating-an-address-space), both roots share this word in the first root's descriptor.
- **Separately allocated child table.** Use Word 3 (`+32`) for P4D, PUD, PMD and PTE pages.

### Returning pages to Linux

[Recycling a frame](#recycling-a-data-frame) returns it to the sandbox's `FrameAllocator`. Linux keeps the host page until the sandbox releases its grant. Even after a [forced shutdown](https://github.com/Plucky923/asterinas/blob/9e94cd9ef37989911afa4d916f5d6ba98117ea7a/kernelet/book/src/design/proposals/2026-11-28-linux-mm-invariants.md#sandbox-shutdown), the endovisor can find every allocated data page through `MetaSlotDesc[]` without relying on vOSTD's allocator state.

Once the vCPUs stop, Linux tears down tenant mappings and waits for outstanding users and callbacks. The endovisor unmaps the data pages, completes TLB invalidation and releases the pages listed in non-null slots. It releases the array pages last, in reverse order, so each entry remains readable until needed.

Before returning each page, Linux clears the [four borrowed words on data pages](#data-frame-metadata) or the [one borrowed word on page-table pages](#page-table-metadata).

## Open questions

### Checkpoint and restore

Copying sandbox memory leaves out the [frame metadata stored in Linux's `struct page`](#data-frame-metadata). Even if sandbox addresses stay fixed, `MetaSlotDesc[]` and user PTEs can still refer to the old host pages.

When can we safely release the original pages? How can we restore the metadata and rebuild the mappings on new pages without leaving stale references?

## Decision and follow-up

Pending review.
