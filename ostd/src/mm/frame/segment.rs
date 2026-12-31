// SPDX-License-Identifier: MPL-2.0

//! A contiguous range of frames.

use core::{fmt::Debug, mem::ManuallyDrop, ops::Range, sync::atomic::Ordering};

use super::{
    Frame, allocator, inc_frame_ref_count,
    meta::{AnyFrameMeta, GetFrameError, MetaSlot},
    metadata,
};
use crate::mm::{AnyUFrameMeta, HasPaddr, HasSize, PAGE_SIZE, Paddr, Split, paddr_to_vaddr};

/// A contiguous range of homogeneous physical memory frames.
///
/// This is a handle to one or multiple contiguous frames. It will be more
/// lightweight than owning an array of frame handles.
///
/// A [`Segment`] always owns at least one frame: an empty segment would
/// retain a physical address it holds no reference to, and its metadata type
/// would be meaningless. All constructors and slicing/splitting operations
/// reject empty ranges.
///
/// A segment holds one reference to each frame.
/// Frames with other owners remain in use after the segment is dropped.
///
/// All the metadata of the frames are homogeneous, i.e., they are of the same
/// type.
#[repr(transparent)]
pub struct Segment<M: AnyFrameMeta + ?Sized> {
    // Invariant: `range.start < range.end`.
    range: Range<Paddr>,
    _marker: core::marker::PhantomData<M>,
}

impl<M: AnyFrameMeta + ?Sized> Debug for Segment<M> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Segment({:#x}..{:#x})", self.range.start, self.range.end)
    }
}

/// A contiguous range of homogeneous untyped physical memory frames that have any metadata.
///
/// In other words, the metadata of the frames are of the same type, and they
/// are untyped, but the type of metadata is not known at compile time. An
/// [`USegment`] as a parameter accepts any untyped segments.
///
/// The usage of this frame will not be changed while this object is alive.
pub type USegment = Segment<dyn AnyUFrameMeta>;

// Each slot in this run is busy with no live metadata. Keep it reserved
// across callbacks, including when unwinding a partially built segment.
struct ReservedFrames(Range<Paddr>);

impl Drop for ReservedFrames {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        for addr in self.0.clone().step_by(PAGE_SIZE) {
            let slot = metadata::get_slot(addr).unwrap();
            // SAFETY: The run contains only exclusively reserved slots.
            unsafe { slot.mark_unused() };
        }
        allocator::get_global_frame_allocator().dealloc(self.0.start, self.0.len());
    }
}

impl<M: AnyFrameMeta + ?Sized> Drop for Segment<M> {
    fn drop(&mut self) {
        // SAFETY: For each frame there would be a forgotten handle
        // when creating the `Segment` object.
        unsafe { release_frames::<M>(&self.range) };
    }
}

/// # Safety
///
/// The caller must ensure that it owns and can drop the frames in `range`
/// and that the metadata type of those frames is `M`.
unsafe fn release_frames<M: AnyFrameMeta + ?Sized>(range: &Range<Paddr>) {
    // The iterator releases the untouched suffix if a destructor unwinds.
    let mut remaining = IntoIter::<M> {
        range: range.clone(),
        _marker: core::marker::PhantomData,
    };
    let mut unused = ReservedFrames(range.start..range.start);
    for frame in remaining.by_ref() {
        let frame = ManuallyDrop::new(frame);
        // SAFETY: We consume that handle here, suppressing Frame::drop.
        if unsafe { frame.slot().release_ref() } {
            unused.0.end += PAGE_SIZE;
        } else {
            // Return the preceding run without including the shared page.
            let next = unused.0.end + PAGE_SIZE;
            drop(unused);
            unused = ReservedFrames(next..next);
        }
    }
    drop(unused);
}

impl<M: AnyFrameMeta + ?Sized> Clone for Segment<M> {
    fn clone(&self) -> Self {
        for paddr in self.range.clone().step_by(PAGE_SIZE) {
            // SAFETY: For each frame there would be a forgotten handle
            // when creating the `Segment` object, so we already have
            // reference counts for the frames.
            unsafe { inc_frame_ref_count(paddr) };
        }
        Self {
            range: self.range.clone(),
            _marker: core::marker::PhantomData,
        }
    }
}

impl<M: AnyFrameMeta> Segment<M> {
    /// Takes ownership of a nonempty run supplied by the frame allocator.
    pub(super) fn from_allocated(
        range: Range<Paddr>,
        zeroed: bool,
        mut metadata_fn: impl FnMut(Paddr) -> M,
    ) -> Self {
        // A callback can try to acquire any page by its physical address.
        // Reserve the entire run before invoking the first callback.
        let mut pending = ReservedFrames(range.start..range.start);
        let mut zero_run: Option<Range<Paddr>> = None;
        for addr in range.clone().step_by(PAGE_SIZE) {
            let (_, prezeroed) = MetaSlot::claim_with_zeroed(addr)
                .expect("allocator returned a frame that is not unused");
            pending.0.end += PAGE_SIZE;
            if zeroed {
                if !prezeroed {
                    match &mut zero_run {
                        Some(run) if run.end == addr => run.end = addr + PAGE_SIZE,
                        Some(run) => {
                            let ptr = paddr_to_vaddr(run.start) as *mut u8;
                            // SAFETY: All slots are exclusively reserved and no frame has
                            // been published.
                            unsafe { core::ptr::write_bytes(ptr, 0, run.len()) };
                            *run = addr..addr + PAGE_SIZE;
                        }
                        None => zero_run = Some(addr..addr + PAGE_SIZE),
                    }
                } else if let Some(run) = zero_run.take() {
                    let ptr = paddr_to_vaddr(run.start) as *mut u8;
                    // SAFETY: All slots are exclusively reserved and no frame has
                    // been published.
                    unsafe { core::ptr::write_bytes(ptr, 0, run.len()) };
                }
            }
        }
        if let Some(run) = zero_run {
            let ptr = paddr_to_vaddr(run.start) as *mut u8;
            // SAFETY: All slots are exclusively reserved and no frame has
            // been published.
            unsafe { core::ptr::write_bytes(ptr, 0, run.len()) };
        }

        Self::from_frames(range, |addr| {
            let metadata = metadata_fn(addr);
            let slot = metadata::get_slot(addr).unwrap();
            // SAFETY: This is the first reserved slot in the pending suffix.
            unsafe { slot.write_meta(metadata) };
            slot.ref_count.store(1, Ordering::Release);
            pending.0.start += PAGE_SIZE;
            Ok(Frame {
                ptr: slot,
                _marker: core::marker::PhantomData,
            })
        })
        .unwrap()
    }

    /// Creates a new [`Segment`] from unused frames.
    ///
    /// The caller must provide a closure to initialize metadata for all the frames.
    /// The closure receives the physical address of the frame and returns the
    /// metadata, which is similar to [`core::array::from_fn`].
    ///
    /// It returns an error if:
    ///  - the physical address is invalid or not aligned;
    ///  - any of the frames cannot be created with a specific reason.
    ///
    /// # Panics
    ///
    /// It panics if the range is empty.
    pub fn from_unused<F>(range: Range<Paddr>, mut metadata_fn: F) -> Result<Self, GetFrameError>
    where
        F: FnMut(Paddr) -> M,
    {
        if !range.start.is_multiple_of(PAGE_SIZE) || !range.end.is_multiple_of(PAGE_SIZE) {
            return Err(GetFrameError::NotAligned);
        }
        if range.end > super::max_paddr() {
            return Err(GetFrameError::OutOfBound);
        }
        assert!(range.start < range.end);
        Self::from_frames(range, |addr| Frame::from_unused(addr, metadata_fn(addr)))
    }

    fn from_frames(
        range: Range<Paddr>,
        mut frame_fn: impl FnMut(Paddr) -> Result<Frame<M>, GetFrameError>,
    ) -> Result<Self, GetFrameError> {
        let mut paddr_iter = range.step_by(PAGE_SIZE);
        // Own the initialized prefix even if a subsequent callback unwinds.
        let mut segment = Self::from(frame_fn(paddr_iter.next().unwrap())?);
        for paddr in paddr_iter {
            let frame = frame_fn(paddr)?;
            let _ = ManuallyDrop::new(frame);
            segment.range.end = paddr + PAGE_SIZE;
        }
        Ok(segment)
    }

    /// Restores the [`Segment`] from the raw physical address range.
    ///
    /// # Safety
    ///
    /// The range must be a forgotten [`Segment`] that matches the type `M`.
    /// It could be manually forgotten by [`core::mem::forget`],
    /// [`ManuallyDrop`], or [`Self::into_raw`].
    ///
    /// The range must be non-empty (`range.start < range.end`), since every
    /// [`Segment`] owns at least one frame.
    pub(crate) unsafe fn from_raw(range: Range<Paddr>) -> Self {
        debug_assert_eq!(range.start % PAGE_SIZE, 0);
        debug_assert_eq!(range.end % PAGE_SIZE, 0);
        debug_assert!(range.start < range.end);
        Self {
            range,
            _marker: core::marker::PhantomData,
        }
    }
}

impl<M: AnyFrameMeta + ?Sized> Split for Segment<M> {
    fn split(self, offset: usize) -> (Self, Self) {
        assert!(
            offset.is_multiple_of(PAGE_SIZE),
            "segment virtual address not aligned for splitting"
        );
        assert!(
            0 < offset && offset < self.size(),
            "segment virtual address out-of-bound for splitting"
        );

        let old = ManuallyDrop::new(self);
        let at = old.range.start + offset;

        (
            Self {
                range: old.range.start..at,
                _marker: core::marker::PhantomData,
            },
            Self {
                range: at..old.range.end,
                _marker: core::marker::PhantomData,
            },
        )
    }
}

impl<M: AnyFrameMeta + ?Sized> Segment<M> {
    /// Gets an extra handle to the frames in the byte offset range.
    ///
    /// The sliced byte offset range in indexed by the offset from the start of
    /// the contiguous frames. The resulting frames holds extra reference counts.
    ///
    /// # Panics
    ///
    /// The function panics if the byte offset range is out of bounds, is
    /// empty, or if any of the ends of the byte offset range is not base-page
    /// aligned.
    pub fn slice(&self, range: &Range<usize>) -> Self {
        assert!(
            range.start.is_multiple_of(PAGE_SIZE) && range.end.is_multiple_of(PAGE_SIZE),
            "segment virtual address not aligned for slicing"
        );
        assert!(
            range.end <= self.size(),
            "segment virtual address out-of-bound for slicing"
        );
        assert!(
            range.start < range.end,
            "segment virtual address empty for slicing"
        );

        let start = self.range.start + range.start;
        let end = self.range.start + range.end;

        for paddr in (start..end).step_by(PAGE_SIZE) {
            // SAFETY: We already have reference counts for the frames since
            // for each frame there would be a forgotten handle when creating
            // the `Segment` object.
            unsafe { inc_frame_ref_count(paddr) };
        }

        Self {
            range: start..end,
            _marker: core::marker::PhantomData,
        }
    }

    /// Forgets the [`Segment`] and gets a raw range of physical addresses.
    pub(crate) fn into_raw(self) -> Range<Paddr> {
        let range = self.range.clone();
        let _ = ManuallyDrop::new(self);
        range
    }
}

impl Segment<dyn AnyFrameMeta> {
    /// Converts a [`Segment`] with a specific metadata type into a
    /// [`Segment<dyn AnyFrameMeta>`].
    ///
    /// This exists because:
    ///
    /// ```ignore
    /// impl<M: AnyFrameMeta + ?Sized> From<Segment<M>> for Segment<dyn AnyFrameMeta>
    /// ```
    ///
    /// will conflict with `impl<T> core::convert::From<T> for T` in crate `core`.
    ///
    /// See also [`Frame::from_unsized`].
    pub fn from_unsized<M: AnyFrameMeta + ?Sized>(
        segment: Segment<M>,
    ) -> Segment<dyn AnyFrameMeta> {
        let seg = ManuallyDrop::new(segment);
        Self {
            range: seg.range.clone(),
            _marker: core::marker::PhantomData,
        }
    }
}

impl<M: AnyFrameMeta + ?Sized> HasPaddr for Segment<M> {
    fn paddr(&self) -> Paddr {
        self.range.start
    }
}

impl<M: AnyFrameMeta + ?Sized> HasSize for Segment<M> {
    fn size(&self) -> usize {
        self.range.end - self.range.start
    }
}

impl<M: AnyFrameMeta + ?Sized> From<Frame<M>> for Segment<M> {
    fn from(frame: Frame<M>) -> Self {
        let pa = frame.paddr();
        let _ = ManuallyDrop::new(frame);
        Self {
            range: pa..pa + PAGE_SIZE,
            _marker: core::marker::PhantomData,
        }
    }
}

impl<M: AnyFrameMeta> From<Segment<M>> for Segment<dyn AnyFrameMeta> {
    fn from(seg: Segment<M>) -> Self {
        Self::from_unsized(seg)
    }
}

impl<M: AnyFrameMeta> TryFrom<Segment<dyn AnyFrameMeta>> for Segment<M> {
    type Error = Segment<dyn AnyFrameMeta>;

    fn try_from(seg: Segment<dyn AnyFrameMeta>) -> Result<Self, Self::Error> {
        // SAFETY: For each page there would be a forgotten handle
        // when creating the `Segment` object.
        let first_frame = unsafe { Frame::<dyn AnyFrameMeta>::from_raw(seg.range.start) };
        let first_frame = ManuallyDrop::new(first_frame);
        if !(first_frame.dyn_meta() as &dyn core::any::Any).is::<M>() {
            return Err(seg);
        }
        // Since segments are homogeneous, we can safely assume that the rest
        // of the frames are of the same type. We just debug-check here.
        #[cfg(debug_assertions)]
        {
            for paddr in seg.range.clone().step_by(PAGE_SIZE) {
                let frame = unsafe { Frame::<dyn AnyFrameMeta>::from_raw(paddr) };
                let frame = ManuallyDrop::new(frame);
                debug_assert!((frame.dyn_meta() as &dyn core::any::Any).is::<M>());
            }
        }
        // SAFETY: The metadata is coerceable and the struct is transmutable.
        Ok(unsafe { core::mem::transmute::<Segment<dyn AnyFrameMeta>, Segment<M>>(seg) })
    }
}

impl<M: AnyUFrameMeta> From<Segment<M>> for USegment {
    fn from(seg: Segment<M>) -> Self {
        // SAFETY: The metadata is coerceable and the struct is transmutable.
        unsafe { core::mem::transmute(seg) }
    }
}

impl TryFrom<Segment<dyn AnyFrameMeta>> for USegment {
    type Error = Segment<dyn AnyFrameMeta>;

    /// Try converting a [`Segment<dyn AnyFrameMeta>`] into [`USegment`].
    ///
    /// If the usage of the page is not the same as the expected usage, it will
    /// return the dynamic page itself as is.
    fn try_from(seg: Segment<dyn AnyFrameMeta>) -> Result<Self, Self::Error> {
        // SAFETY: For each page there would be a forgotten handle
        // when creating the `Segment` object.
        let first_frame = unsafe { Frame::<dyn AnyFrameMeta>::from_raw(seg.range.start) };
        let first_frame = ManuallyDrop::new(first_frame);
        if !first_frame.dyn_meta().is_untyped() {
            return Err(seg);
        }
        // Since segments are homogeneous, we can safely assume that the rest
        // of the frames are of the same type. We just debug-check here.
        #[cfg(debug_assertions)]
        {
            for paddr in seg.range.clone().step_by(PAGE_SIZE) {
                let frame = unsafe { Frame::<dyn AnyFrameMeta>::from_raw(paddr) };
                let frame = ManuallyDrop::new(frame);
                debug_assert!(frame.dyn_meta().is_untyped());
            }
        }
        // SAFETY: The metadata is coerceable and the struct is transmutable.
        Ok(unsafe { core::mem::transmute::<Segment<dyn AnyFrameMeta>, USegment>(seg) })
    }
}

pub use self::iter::IntoIter;

mod iter {
    use core::{marker::PhantomData, ops::Range};

    use super::{Frame, Segment};
    use crate::mm::{PAGE_SIZE, Paddr, frame::meta::AnyFrameMeta};

    /// A consuming iterator over the [`Frame`]s in a [`Segment`].
    ///
    /// It is created by the [`IntoIterator`] implementation of [`Segment`].
    /// Dropping the iterator releases the frames that have not been consumed
    /// yet.
    pub struct IntoIter<M: AnyFrameMeta + ?Sized> {
        pub(super) range: Range<Paddr>,
        pub(super) _marker: PhantomData<M>,
    }

    impl<M: AnyFrameMeta + ?Sized> Iterator for IntoIter<M> {
        type Item = Frame<M>;

        fn next(&mut self) -> Option<Self::Item> {
            if self.range.start < self.range.end {
                // SAFETY: Each frame in the range would be a handle forgotten
                // when creating the `Segment` object.
                let frame = unsafe { Frame::<M>::from_raw(self.range.start) };
                self.range.start += PAGE_SIZE;
                // The end cannot be non-page-aligned.
                debug_assert!(self.range.start <= self.range.end);
                Some(frame)
            } else {
                None
            }
        }
    }

    impl<M: AnyFrameMeta + ?Sized> Drop for IntoIter<M> {
        fn drop(&mut self) {
            if self.range.is_empty() {
                return;
            }
            // SAFETY: For each frame there would be a forgotten handle
            // when creating the `Segment` object.
            unsafe { super::release_frames::<M>(&self.range) };
        }
    }

    impl<M: AnyFrameMeta + ?Sized> IntoIterator for Segment<M> {
        type Item = Frame<M>;
        type IntoIter = IntoIter<M>;

        fn into_iter(self) -> Self::IntoIter {
            IntoIter {
                range: self.into_raw(),
                _marker: PhantomData,
            }
        }
    }
}
