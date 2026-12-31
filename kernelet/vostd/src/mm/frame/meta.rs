// SPDX-License-Identifier: MPL-2.0

//! One metadata slot per grant page, including the pages occupied by the slots.

use core::{
    cell::UnsafeCell,
    mem::{MaybeUninit, offset_of},
    sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

pub(super) use super::metadata::get_slot;
pub use super::metadata::{AnyFrameMeta, GetFrameError};
use super::{MAX_PADDR, MIN_PADDR, allocator};
pub use crate::impl_frame_meta_for;
use crate::{
    abi::BootArgs,
    mm::{HostPaddr, PAGE_SIZE, Paddr, Vaddr},
};

/// Bytes available for type-specific metadata, including intrusive links.
pub const FRAME_METADATA_MAX_SIZE: usize = 40;
/// Maximum alignment of a metadata value.
pub const FRAME_METADATA_MAX_ALIGN: usize = 64;

pub(super) type ListId = u32;
pub(super) type AtomicListId = AtomicU32;
pub(super) const REF_COUNT_UNUSED: u32 = u32::MAX;
pub(super) const REF_COUNT_UNIQUE: u32 = u32::MAX - 1;
pub(super) const REF_COUNT_UNUSED_ZEROED: u32 = u32::MAX - 2;
pub(super) const REF_COUNT_MAX: u32 = i32::MAX as u32;

// The endovisor changes the last word only while the balloon owns this slot.
#[repr(C, align(64))]
pub(in crate::mm) struct MetaSlot {
    pub(super) storage: UnsafeCell<MaybeUninit<[u8; FRAME_METADATA_MAX_SIZE]>>,
    pub(super) ref_count: AtomicU32,
    pub(super) in_list: AtomicListId,
    pub(super) vtable_ptr: UnsafeCell<MaybeUninit<core::ptr::DynMetadata<dyn AnyFrameMeta>>>,
    page: AtomicUsize,
}

const _: () = {
    assert!(size_of::<MetaSlot>() == 64);
    assert!(offset_of!(MetaSlot, storage) == 0);
    assert!(offset_of!(MetaSlot, ref_count) == 40);
    assert!(offset_of!(MetaSlot, in_list) == 44);
    assert!(offset_of!(MetaSlot, vtable_ptr) == 48);
    assert!(offset_of!(MetaSlot, page) == 56);
};

impl MetaSlot {
    /// # Safety
    ///
    /// The caller must exclusively own a busy slot with no live metadata, and
    /// every byte of the backing page must be zero.
    #[inline]
    pub(super) unsafe fn mark_unused_zeroed(&self) {
        debug_assert_eq!(self.ref_count.load(Ordering::Relaxed), 0);
        // Pairs with claim_with_zeroed so the next owner observes the zeroed page.
        self.ref_count
            .store(REF_COUNT_UNUSED_ZEROED, Ordering::Release);
    }

    pub(super) fn reference_count(&self) -> u64 {
        let count = self.ref_count.load(Ordering::Relaxed);
        debug_assert!(count < REF_COUNT_MAX);
        count.into()
    }
}

struct Grant {
    base: Vaddr,
    vmemmap: Vaddr,
    page_stride: usize,
}

static GRANT: spin::Once<Grant> = spin::Once::new();
pub(crate) static OWNER_CHECKS: AtomicU64 = AtomicU64::new(0);

fn grant() -> &'static Grant {
    GRANT.get().expect("grant not initialized")
}

/// Installs the metadata array and gives only data pages to the allocator.
///
/// # Safety
///
/// Call once on vCPU 0 before any allocation.
/// The boot CPU must have exclusive access to the grant's data pages.
/// The endovisor must map and zero the initial prefix of `grant_initial_bytes`,
/// initialize its host page links and leave the rest of the range unmapped.
/// `args.balloon_shared` must point to a zeroed, properly aligned `Shared` outside the grant.
/// The record and the slot array must stay mapped until the last carrier exits.
pub(crate) unsafe fn init(args: &BootArgs) {
    let base = args.grant_base as usize;
    let len = args.grant_max_bytes as usize;
    let initial = args.grant_initial_bytes as usize;
    let end = base.checked_add(len).expect("grant address overflow");
    assert!(base != 0 && base.is_multiple_of(PAGE_SIZE));
    assert!(len.is_multiple_of(PAGE_SIZE));
    let count = len / PAGE_SIZE;
    let reserved = (count * size_of::<MetaSlot>()).next_multiple_of(PAGE_SIZE);
    assert!(reserved < initial && initial <= len && initial.is_multiple_of(PAGE_SIZE));
    let page_stride = args.sizeof_struct_page as usize;
    assert!(page_stride >= BACK_PTR_OFFSET + size_of::<Vaddr>());
    assert!(page_stride.is_multiple_of(align_of::<Vaddr>()));
    GRANT.call_once(|| Grant {
        base,
        vmemmap: args.vmemmap_base as usize,
        page_stride,
    });

    // The host has zeroed in_list and initialized page. The other private
    // fields may remain uninitialized until the frame is first acquired.
    // The remaining slots stay busy (zero) until mem_assign succeeds.
    for i in reserved / PAGE_SIZE..initial / PAGE_SIZE {
        // SAFETY: All slots lie in the reserved prefix and no other CPU
        // can access them yet. The prefix itself stays inaccessible to get_slot.
        // The endovisor zeroes all initial grant data pages with `__GFP_ZERO`.
        let slot = unsafe { &*(base as *const MetaSlot).add(i) };
        slot.ref_count
            .store(REF_COUNT_UNUSED_ZEROED, Ordering::Relaxed);
    }
    MIN_PADDR.store(base + reserved, Ordering::Relaxed);
    MAX_PADDR.store(end, Ordering::Relaxed);
    // SAFETY: The boot contract guarantees exclusive access and a live shared
    // record. The checked boundaries exclude the array. Only mapped data
    // slots were marked unused above. All other slots retain the busy value.
    unsafe { allocator::init(args, base + reserved, base + initial, end) };
}

pub(super) mod mapping {
    use super::{MetaSlot, grant};
    use crate::mm::{Paddr, PagingConstsTrait, Vaddr};

    pub(in crate::mm::frame) fn frame_to_meta<C: PagingConstsTrait>(paddr: Paddr) -> Vaddr {
        let base = grant().base;
        base + (paddr - base) / C::BASE_PAGE_SIZE * size_of::<MetaSlot>()
    }

    pub(in crate::mm::frame) fn meta_to_frame<C: PagingConstsTrait>(vaddr: Vaddr) -> Paddr {
        let base = grant().base;
        base + (vaddr - base) / size_of::<MetaSlot>() * C::BASE_PAGE_SIZE
    }
}

/// Returns the host physical address of a granted data frame.
pub(in crate::mm) fn to_host(paddr: Paddr) -> HostPaddr {
    let grant = grant();
    let slot = get_slot(paddr).expect("mapping outside the data pages");
    let offset = slot
        .page
        .load(Ordering::Acquire)
        .checked_sub(grant.vmemmap)
        .expect("invalid Linux page");
    assert!(offset.is_multiple_of(grant.page_stride));
    let pfn = offset / grant.page_stride;
    HostPaddr(pfn * PAGE_SIZE)
}

// The endovisor statically checks offsetof(struct page, __folio_index).
const BACK_PTR_OFFSET: usize = 32;

/// Recovers a sandbox address from a tracked RAM leaf.
///
/// # Safety
///
/// The caller must hold the mapping stable or own the reference transferred
/// by the removed leaf. The frame must belong to this grant.
pub(in crate::mm) unsafe fn from_host(host: HostPaddr) -> Paddr {
    // SAFETY: The leaf's reference keeps the frame alive.
    let paddr = unsafe { checked_paddr(host) };
    OWNER_CHECKS.fetch_add(1, Ordering::Relaxed);
    paddr
}

/// Releases a batch of unmapped references, counting their checks together.
///
/// # Safety
///
/// Each address must own a reference from a removed data PTE. The caller
/// must have synchronously invalidated the removed translations.
pub(in crate::mm) unsafe fn release_mappings(hosts: &[HostPaddr]) {
    for &host in hosts {
        // SAFETY: Each removed leaf transfers one reference, even when
        // several entries in this batch mapped the same data frame.
        drop(unsafe { super::UFrame::from_raw(checked_paddr(host)) });
    }
    OWNER_CHECKS.fetch_add(hosts.len() as u64, Ordering::Relaxed);
}

/// Looks up a frame through its Linux page descriptor.
///
/// # Safety
///
/// `host` must identify a frame in this grant that the caller keeps alive
/// for the duration of the lookup.
unsafe fn checked_paddr(host: HostPaddr) -> Paddr {
    let grant = grant();
    let page = grant.vmemmap + host.0 / PAGE_SIZE * grant.page_stride;
    // SAFETY: The caller guarantees a live descriptor and the host owns
    // this word exclusively while the frame has a mapping reference.
    let back = unsafe { *((page + BACK_PTR_OFFSET) as *const Vaddr) };
    let offset = back
        .checked_sub(grant.base)
        .expect("invalid grant back pointer");
    assert!(offset.is_multiple_of(size_of::<MetaSlot>()));
    let index = offset / size_of::<MetaSlot>();
    assert!(index < (super::max_paddr() - grant.base) / PAGE_SIZE);
    let paddr = grant.base + index * PAGE_SIZE;
    let slot = get_slot(paddr).expect("leaf maps reserved metadata");
    assert_eq!(
        slot.page.load(Ordering::Acquire),
        page,
        "inconsistent grant links"
    );
    assert!((1..REF_COUNT_MAX).contains(&slot.ref_count.load(Ordering::Acquire)));
    paddr
}
