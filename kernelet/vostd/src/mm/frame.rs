// SPDX-License-Identifier: MPL-2.0

//! Physical memory frames, handed out of the grant.
//!
//! The grant is a sorted collection of host pages, described in
//! [`BootArgs`]. It is all the physical memory the kernelet has. The allocator
//! is a bitmap.
//!
//! A frame carries a reference count, as real OSTD's do in their metadata
//! slot: a [`Frame`] handle is one counted reference, `Clone` takes another,
//! and the frame goes back to the allocator when the last one drops. That is
//! what `VmSpace` needs, because a mapping *is* a counted reference, held by
//! the page-table entry: `map` turns a handle into a raw entry with
//! [`Frame::into_raw`], `unmap` turns the entry back into a handle with
//! [`Frame::from_raw`], and `query` lends a [`FrameRef`]. The kernel proper's
//! copy-on-write reuses a frame in place when `reference_count() == 1`, so the
//! count has to be the tree's.
//!
//! [`BootArgs`]: crate::abi::BootArgs

use core::{
    marker::PhantomData,
    mem::ManuallyDrop,
    ops::Deref,
    sync::atomic::{AtomicU64, Ordering},
};

use super::Paddr;

/// Makes a structure usable as frame metadata.
///
/// Each allocated frame owns its metadata until its last counted reference drops.
pub trait AnyFrameMeta: core::any::Any + Send + Sync + 'static {}

impl AnyFrameMeta for () {}

/// Declares metadata for a page whose contents are accessible as bytes.
#[macro_export]
macro_rules! impl_untyped_frame_meta_for {
    ($ty:ty) => {
        impl $crate::mm::frame::AnyFrameMeta for $ty {}
        impl $crate::mm::frame::untyped::AnyUFrameMeta for $ty {}
    };
}

/// How many times [`Frame::from_raw`] checked a frame's ownership, for the
/// concurrency test.
pub(crate) static OWNER_CHECKS: AtomicU64 = AtomicU64::new(0);

/// A handle to a frame of the grant: one counted reference.
pub struct Frame<M: AnyFrameMeta + ?Sized = ()> {
    paddr: Paddr,
    _marker: PhantomData<M>,
}

impl<M: AnyFrameMeta + ?Sized> core::fmt::Debug for Frame<M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("Frame").field(&self.paddr).finish()
    }
}

impl<M: AnyFrameMeta> Frame<M> {
    /// Borrows the metadata installed when this frame was allocated.
    pub fn meta(&self) -> &M {
        allocator::metadata(self)
            .downcast_ref()
            .expect("frame metadata type")
    }
}

impl<M: AnyFrameMeta + ?Sized> Frame<M> {
    /// Takes over a reference that was turned into a raw address by
    /// [`Self::into_raw`], typically one a page-table entry held.
    ///
    /// Checks that the address lies in the grant and currently has a nonzero
    /// reference count. Reuse of the same address cannot be detected.
    ///
    /// # Safety
    ///
    /// The caller must return exactly one still-owned reference previously
    /// transferred by `into_raw`, with metadata compatible with `M`.
    #[track_caller]
    pub(crate) unsafe fn from_raw(paddr: Paddr) -> Self {
        OWNER_CHECKS.fetch_add(1, Ordering::Relaxed);
        allocator::note_from_raw(paddr, core::panic::Location::caller());
        let refs = allocator::refcount(paddr)
            .unwrap_or_else(|| panic!("Frame::from_raw({:#x}): not a frame of the grant", paddr));
        assert!(
            refs > 0,
            "Frame::from_raw({:#x}): a stale frame, already given back",
            paddr
        );
        Self::from_raw_unchecked(paddr)
    }

    fn from_raw_unchecked(paddr: Paddr) -> Self {
        Self {
            paddr,
            _marker: PhantomData,
        }
    }

    /// Gives up the handle without dropping its reference.
    pub(crate) fn into_raw(self) -> Paddr {
        let paddr = self.paddr;
        core::mem::forget(self);
        paddr
    }

    /// Returns the number of counted references to this frame.
    pub fn reference_count(&self) -> u64 {
        allocator::refcount(self.paddr).unwrap_or(0) as u64
    }

    /// Borrows a reference without counting it.
    pub fn borrow(&self) -> FrameRef<'_, M> {
        // SAFETY: the borrow does not outlive `self`, which holds a reference.
        unsafe { FrameRef::borrow_paddr(self.paddr) }
    }
}

// SAFETY: the grant is page-aligned and its addresses are nonzero. A raw
// token carries exactly one frame reference and is never dereferenced.
unsafe impl<M: AnyFrameMeta + ?Sized> crate::sync::non_null::NonNullPtr for Frame<M> {
    type Target = PhantomData<Self>;
    type Ref<'a> = FrameRef<'a, M>;
    const ALIGN_BITS: u32 = super::PAGE_SIZE.trailing_zeros();

    fn into_raw(self) -> core::ptr::NonNull<Self::Target> {
        core::ptr::NonNull::new(Frame::into_raw(self) as *mut _).unwrap()
    }

    unsafe fn from_raw(ptr: core::ptr::NonNull<Self::Target>) -> Self {
        // SAFETY: the caller transfers the reference represented by this token.
        unsafe { Frame::from_raw(ptr.as_ptr().addr()) }
    }

    unsafe fn raw_as_ref<'a>(ptr: core::ptr::NonNull<Self::Target>) -> FrameRef<'a, M> {
        // SAFETY: the caller holds the reference for the duration of the borrow.
        unsafe { FrameRef::borrow_paddr(ptr.as_ptr().addr()) }
    }

    fn ref_as_raw(value: FrameRef<'_, M>) -> core::ptr::NonNull<Self::Target> {
        core::ptr::NonNull::new(value.inner.paddr as *mut _).unwrap()
    }
}

impl<M: AnyFrameMeta + ?Sized> Clone for Frame<M> {
    fn clone(&self) -> Self {
        allocator::inc_ref(self.paddr);
        Self::from_raw_unchecked(self.paddr)
    }
}

impl<M: AnyFrameMeta + ?Sized> PartialEq for Frame<M> {
    fn eq(&self, other: &Self) -> bool {
        self.paddr == other.paddr
    }
}

impl<M: AnyFrameMeta + ?Sized> Eq for Frame<M> {}

impl<M: AnyFrameMeta + ?Sized> super::HasPaddr for Frame<M> {
    fn paddr(&self) -> Paddr {
        self.paddr
    }
}

impl<M: AnyFrameMeta + ?Sized> super::HasSize for Frame<M> {
    fn size(&self) -> usize {
        super::PAGE_SIZE
    }
}

impl<M: AnyFrameMeta + ?Sized> Drop for Frame<M> {
    fn drop(&mut self) {
        // SAFETY: this handle owns one reference, consumed by its destructor.
        unsafe { allocator::dec_ref(self.paddr) };
    }
}

/// A borrowed reference to a frame: what real OSTD's `FrameRef` is. Lent by a
/// page table (`query`) for as long as the cursor is borrowed.
pub struct FrameRef<'a, M: AnyFrameMeta + ?Sized> {
    inner: ManuallyDrop<Frame<M>>,
    _marker: PhantomData<&'a Frame<M>>,
}

impl<M: AnyFrameMeta + ?Sized> FrameRef<'_, M> {
    /// # Safety
    ///
    /// Something must hold a counted reference to the frame at `paddr` for the
    /// borrow's whole lifetime.
    pub(crate) unsafe fn borrow_paddr(paddr: Paddr) -> Self {
        let refs = allocator::refcount(paddr).unwrap_or(0);
        assert!(refs > 0, "FrameRef of a free frame {:#x}", paddr);
        Self {
            inner: ManuallyDrop::new(Frame::from_raw_unchecked(paddr)),
            _marker: PhantomData,
        }
    }
}

impl<M: AnyFrameMeta + ?Sized> Deref for FrameRef<'_, M> {
    type Target = Frame<M>;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl<M: AnyFrameMeta + ?Sized> core::fmt::Debug for FrameRef<'_, M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("FrameRef")
            .field("paddr", &self.inner.paddr)
            .finish()
    }
}

impl<M: untyped::AnyUFrameMeta + ?Sized> super::io::util::HasVmReaderWriter for Frame<M> {
    type Types = super::io::util::VmReaderWriterIdentity;

    fn reader(&self) -> super::VmReader<'_, super::Infallible> {
        // SAFETY: This handle keeps the frame's direct-map alias valid.
        unsafe {
            super::VmReader::from_kernel_range(super::paddr_to_vaddr(self.paddr), super::PAGE_SIZE)
        }
    }

    fn writer(&self) -> super::VmWriter<'_, super::Infallible> {
        // SAFETY: Frame contents are untyped. The handle retains the backing page.
        unsafe {
            super::VmWriter::from_kernel_range(super::paddr_to_vaddr(self.paddr), super::PAGE_SIZE)
        }
    }
}

pub mod untyped {
    //! Untyped frames: frames that may be mapped into user space.

    use super::{AnyFrameMeta, Frame};

    /// Makes a structure usable as untyped frame metadata.
    pub trait AnyUFrameMeta: AnyFrameMeta {}

    impl AnyUFrameMeta for () {}

    /// A smart pointer to an untyped frame with any metadata.
    pub type UFrame = Frame<dyn AnyUFrameMeta>;

    impl<M: AnyUFrameMeta> From<Frame<M>> for UFrame {
        fn from(frame: Frame<M>) -> Self {
            Frame::from_raw_unchecked(frame.into_raw())
        }
    }
}

pub mod segment;

pub mod allocator;
