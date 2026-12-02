// SPDX-License-Identifier: MPL-2.0

//! The grant's bitmap frame allocator, and every frame's reference count.

use alloc::{boxed::Box, vec, vec::Vec};
use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering},
};

use super::{segment::Segment, AnyFrameMeta, Frame};
use crate::{
    mm::{self, Paddr},
    prelude::Result,
    sync::{LocalIrqDisabled, SpinLock},
    Error,
};

type ErasedMetadata = dyn core::any::Any + Send + Sync;
struct FrameInfo {
    metadata: UnsafeCell<Option<Box<ErasedMetadata>>>,
    refs: AtomicU32,
    last_from_raw: AtomicPtr<core::panic::Location<'static>>,
}

// SAFETY: The allocator initializes metadata before sharing the frame. The
// last reference releases it before returning the slot to the free bitmap.
unsafe impl Sync for FrameInfo {}

struct Grant {
    paddrs: &'static [Paddr],
    info: Box<[FrameInfo]>,
    free: SpinLock<FreeFrames, LocalIrqDisabled>,
}

impl Grant {
    fn index(&self, paddr: Paddr) -> Option<usize> {
        self.paddrs.binary_search(&paddr).ok()
    }
}

static GRANT: spin::Once<Grant> = spin::Once::new();

fn grant() -> &'static Grant {
    GRANT.get().expect("frame allocator not initialized")
}

pub(super) fn metadata<M: AnyFrameMeta>(frame: &Frame<M>) -> &ErasedMetadata {
    let slot = &grant().info[grant().index(frame.paddr).unwrap()].metadata;
    // SAFETY: the caller's counted reference keeps the metadata alive.
    unsafe { (&*slot.get()).as_deref().unwrap() }
}

fn install_metadata<M: AnyFrameMeta>(info: &FrameInfo, value: M) -> Result<()> {
    let value = Box::try_new(value).map_err(|_| Error::NoMemory)?;
    // SAFETY: the caller has exclusive ownership of a fresh allocation.
    unsafe {
        *info.metadata.get() = Some(value);
    }
    Ok(())
}

/// A set bit denotes an available frame. Keep the first candidate word so
/// repeated single-page requests do not rescan the allocated prefix.
struct FreeFrames {
    words: Vec<u64>,
    first_word: usize,
}

const BITS_PER_WORD: usize = u64::BITS as usize;

impl FreeFrames {
    fn new(count: usize) -> Self {
        let mut words = vec![u64::MAX; count.div_ceil(BITS_PER_WORD)];
        if !count.is_multiple_of(BITS_PER_WORD) {
            *words.last_mut().unwrap() = (1 << (count % BITS_PER_WORD)) - 1;
        }
        Self {
            words,
            first_word: 0,
        }
    }

    fn take(&mut self, count: usize, paddrs: &[Paddr]) -> Option<usize> {
        let word = *self.words.get(self.first_word)?;
        let mut start = self.first_word * BITS_PER_WORD + word.trailing_zeros() as usize;
        if count > 1 {
            let mut run = 0;
            let end = (start..paddrs.len()).find(|&i| {
                if self.words[i / BITS_PER_WORD] & (1 << (i % BITS_PER_WORD)) == 0 {
                    run = 0;
                } else if run == 0 || paddrs[i] - paddrs[i - 1] != mm::PAGE_SIZE {
                    run = 1;
                } else {
                    run += 1;
                }
                run == count
            })?;
            start = end + 1 - count;
        }
        for i in start..start + count {
            self.words[i / BITS_PER_WORD] &= !(1 << (i % BITS_PER_WORD));
        }
        while self.words.get(self.first_word) == Some(&0) {
            self.first_word += 1;
        }
        Some(start)
    }

    fn give_back(&mut self, i: usize) {
        self.words[i / BITS_PER_WORD] |= 1 << (i % BITS_PER_WORD);
        self.first_word = self.first_word.min(i / BITS_PER_WORD);
    }
}

/// How many frames are allocated now, for the tests' leak checks.
static IN_USE: AtomicUsize = AtomicUsize::new(0);

static PEAK_IN_USE: AtomicUsize = AtomicUsize::new(0);

/// Records the physical pages supplied at boot.
///
/// # Safety
///
/// The addresses must be nonzero, page-aligned and strictly increasing. Each must
/// name a writable frame owned exclusively by this guest for its entire lifetime.
pub(crate) unsafe fn init(paddrs: &'static [Paddr]) {
    assert!(!paddrs.is_empty() && paddrs[0] != 0);
    GRANT.call_once(|| Grant {
        paddrs,
        info: (0..paddrs.len())
            .map(|_| FrameInfo {
                metadata: UnsafeCell::new(None),
                refs: AtomicU32::new(0),
                last_from_raw: AtomicPtr::new(core::ptr::null_mut()),
            })
            .collect(),
        free: SpinLock::new(FreeFrames::new(paddrs.len())),
    });
}

/// The frame's reference count, or `None` for an address outside the grant.
pub(super) fn refcount(paddr: Paddr) -> Option<u32> {
    grant()
        .index(paddr)
        .map(|i| grant().info[i].refs.load(Ordering::Acquire))
}

pub(super) fn inc_ref(paddr: Paddr) {
    let i = grant()
        .index(paddr)
        .expect("inc_ref of a frame outside the grant");
    let old = grant().info[i].refs.fetch_add(1, Ordering::Relaxed);
    assert!(
        (1..=i32::MAX as u32).contains(&old),
        "invalid frame reference count at {:#x}",
        paddr
    );
}

/// Where each frame's reference was last taken back from a page table, for
/// the report of a reference dropped twice.
pub(super) fn note_from_raw(paddr: Paddr, at: &'static core::panic::Location<'static>) {
    if let Some(i) = grant().index(paddr) {
        grant().info[i]
            .last_from_raw
            .store(at as *const _ as *mut _, Ordering::Relaxed);
    }
}

/// Releases a counted reference to a grant frame.
///
/// # Safety
///
/// The caller must own the reference being released and must never use it again.
pub(super) unsafe fn dec_ref(paddr: Paddr) {
    let Some(i) = grant().index(paddr) else {
        return;
    };
    let old = grant().info[i].refs.fetch_sub(1, Ordering::Release);
    if old == 0 {
        let at = grant().info[i].last_from_raw.load(Ordering::Relaxed);
        if at.is_null() {
            panic!(
                "a reference dropped on a free frame {:#x} (never taken back from a table)",
                paddr
            );
        }
        // SAFETY: only `&'static Location`s are stored.
        let at = unsafe { &*at };
        panic!(
            "a reference dropped on a free frame {:#x}; last taken back from a table at {}",
            paddr, at
        );
    }
    if old == 1 {
        core::sync::atomic::fence(Ordering::Acquire);
        // SAFETY: No handle remains. Keep the bitmap slot allocated until
        // the destructor finishes, as it may allocate more frames.
        drop(unsafe { (&mut *grant().info[i].metadata.get()).take() });
        let mut free = grant().free.lock();
        free.give_back(i);
        IN_USE.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Total frames in the sandbox's initial grant.
pub fn total_frames() -> usize {
    grant().paddrs.len()
}

/// How many frames of the grant are allocated.
pub fn frames_in_use() -> usize {
    IN_USE.load(Ordering::Relaxed)
}

/// Highest number of grant-backed frames simultaneously in use since boot.
pub fn peak_frames_in_use() -> usize {
    PEAK_IN_USE.load(Ordering::Relaxed)
}

/// Allocates adjacent grant frames and initializes their reference counts.
fn alloc(nframes: usize) -> Option<usize> {
    let total = grant().paddrs.len();
    if nframes == 0 || nframes > total {
        return None;
    }
    let mut free = grant().free.lock();
    let start = free.take(nframes, grant().paddrs)?;
    for info in &grant().info[start..start + nframes] {
        info.refs.store(1, Ordering::Relaxed);
        info.last_from_raw
            .store(core::ptr::null_mut(), Ordering::Relaxed);
    }
    let in_use = IN_USE.fetch_add(nframes, Ordering::Relaxed) + nframes;
    PEAK_IN_USE.fetch_max(in_use, Ordering::Relaxed);
    Some(start)
}

fn zero(paddr: Paddr, nframes: usize) {
    // SAFETY: the run was just allocated out of the grant, so its linear-map
    // alias is valid for writes of `nframes` pages.
    unsafe {
        core::ptr::write_bytes(
            mm::paddr_to_vaddr(paddr) as *mut u8,
            0,
            nframes * mm::PAGE_SIZE,
        )
    };
}

/// Options for allocating physical memory frames.
pub struct FrameAllocOptions {
    zeroed: bool,
}

impl Default for FrameAllocOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameAllocOptions {
    /// Creates new options for allocating frames.
    pub fn new() -> Self {
        Self { zeroed: true }
    }

    /// Sets whether the allocated frames should be initialized with zeros.
    pub fn zeroed(&mut self, zeroed: bool) -> &mut Self {
        self.zeroed = zeroed;
        self
    }

    /// Allocates a single untyped frame without metadata.
    pub fn alloc_frame(&self) -> Result<Frame<()>> {
        self.alloc_frame_with(())
    }

    /// Allocates a single frame with additional metadata.
    pub fn alloc_frame_with<M: AnyFrameMeta>(&self, metadata: M) -> Result<Frame<M>> {
        let index = alloc(1).ok_or(Error::NoMemory)?;
        let paddr = grant().paddrs[index];
        if self.zeroed {
            zero(paddr, 1);
        }
        let frame = Frame::from_raw_unchecked(paddr);
        install_metadata(&grant().info[index], metadata)?;
        Ok(frame)
    }

    /// Allocates a contiguous range of frames.
    pub fn alloc_segment(&self, nframes: usize) -> Result<Segment<()>> {
        self.alloc_segment_with(nframes, |_| ())
    }

    /// Allocates a contiguous range of frames with additional metadata.
    pub fn alloc_segment_with<M: AnyFrameMeta, F>(
        &self,
        nframes: usize,
        mut metadata_fn: F,
    ) -> Result<Segment<M>>
    where
        F: FnMut(Paddr) -> M,
    {
        if nframes == 0 {
            return Err(Error::InvalidArgs);
        }
        let start = alloc(nframes).ok_or(Error::NoMemory)?;
        let paddr = grant().paddrs[start];
        if self.zeroed {
            zero(paddr, nframes);
        }
        let range = paddr..paddr + nframes * mm::PAGE_SIZE;
        let segment = Segment::from_range(range.clone());
        for (addr, info) in range
            .step_by(mm::PAGE_SIZE)
            .zip(&grant().info[start..start + nframes])
        {
            install_metadata(info, metadata_fn(addr))?;
        }
        Ok(segment)
    }
}
