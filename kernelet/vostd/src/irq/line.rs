// SPDX-License-Identifier: MPL-2.0

//! Instance-local IRQ lines.
//! Callback removal synchronizes with dispatch.

use alloc::{
    boxed::Box,
    sync::{Arc, Weak},
    vec::Vec,
};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::{
    Error, Result,
    arch::trap::TrapFrame,
    sync::{LocalIrqDisabled, RwLock, SpinLock, WriteIrqDisabled},
};

pub type IrqCallbackFunction = dyn Fn(&TrapFrame) + Send + Sync + 'static;
struct Entry {
    callbacks: RwLock<Vec<(usize, Box<IrqCallbackFunction>)>, WriteIrqDisabled>,
}
static ENTRIES: [Entry; IRQ_LINES] = [const {
    Entry {
        callbacks: RwLock::new(Vec::new()),
    }
}; IRQ_LINES];
struct Allocator {
    used: [bool; IRQ_LINES],
    owners: [Option<Weak<LineOwner>>; IRQ_LINES],
}
static ALLOCATED: SpinLock<Allocator, LocalIrqDisabled> = SpinLock::new(Allocator {
    used: [false; IRQ_LINES],
    owners: [const { None }; IRQ_LINES],
});
static NEXT_CALLBACK_ID: AtomicUsize = AtomicUsize::new(1);
static PENDING_WORDS_ADDR: AtomicUsize = AtomicUsize::new(0);

/// Installs the shared pending-line record.
///
/// # Safety
/// The address must be zero or an aligned pointer to IRQ_PENDING_WORDS atomics,
/// valid for the image lifetime. Only boot initialization may replace it.
pub(crate) unsafe fn init_lines(address: usize) {
    PENDING_WORDS_ADDR.store(address, Ordering::Release);
}

include!(concat!(env!("OUT_DIR"), "/typedio_irq_constants.rs"));
const WORD_BITS: usize = u64::BITS as usize;
const DISPATCH_BATCH: usize = 8;

fn pending_words() -> Option<&'static [AtomicU64; IRQ_PENDING_WORDS]> {
    let address = PENDING_WORDS_ADDR.load(Ordering::Acquire);
    if address == 0 {
        return None;
    }
    // SAFETY: init_lines requires aligned atomics retained for the image lifetime.
    Some(unsafe { &*(address as *const [AtomicU64; IRQ_PENDING_WORDS]) })
}

#[derive(Debug)]
struct LineOwner(u8);
impl Drop for LineOwner {
    fn drop(&mut self) {
        let mut allocated = ALLOCATED.lock();
        if let Some(words) = pending_words() {
            let num = self.0 as usize;
            words[num / WORD_BITS].fetch_and(!(1 << (num % WORD_BITS)), Ordering::AcqRel);
        }
        allocated.used[self.0 as usize] = false;
        allocated.owners[self.0 as usize] = None;
    }
}

/// A virtual IRQ line.
/// Clones share its number but own their callbacks separately.
///
/// Dropping a handle unregisters its callbacks and waits for current dispatch.
/// Do not remove a line's callbacks from inside a callback on that same line.
/// Device bindings must retain a clone until the host stops publishing that line.
#[derive(Debug)]
pub struct IrqLine {
    inner: Arc<LineOwner>,
    callbacks: Vec<usize>,
}

impl IrqLine {
    /// Allocates one of the instance's [`IRQ_LINES`] line numbers.
    pub fn alloc() -> Result<Self> {
        let mut allocated = ALLOCATED.lock();
        let num = allocated
            .used
            .iter()
            .position(|used| !used)
            .ok_or(Error::NotEnoughResources)?;
        allocated.used[num] = true;
        drop(allocated);
        Self::new(num as u8)
    }

    /// Allocates a particular instance-local line number.
    pub fn alloc_specific(num: u8) -> Result<Self> {
        let mut allocated = ALLOCATED.lock();
        if allocated.used[num as usize] {
            return Err(Error::NotEnoughResources);
        }
        allocated.used[num as usize] = true;
        drop(allocated);
        Self::new(num)
    }

    fn new(num: u8) -> Result<Self> {
        // On allocation failure, dropping LineOwner releases the reserved number.
        let inner = Arc::try_new(LineOwner(num)).map_err(|_| Error::NoMemory)?;
        ALLOCATED.lock().owners[num as usize] = Some(Arc::downgrade(&inner));
        Ok(Self {
            inner,
            callbacks: Vec::new(),
        })
    }

    /// Returns the line number.
    pub fn num(&self) -> u8 {
        self.inner.0
    }

    /// Raises this virtual line on the calling vCPU.
    /// This is used for image-local readiness changes after a host record is consumed.
    pub fn raise(&self) {
        let _guard = super::disable_local();
        let words = pending_words().expect("virtual IRQ record is not initialized");
        let num = self.num() as usize;
        words[num / WORD_BITS].fetch_or(1 << (num % WORD_BITS), Ordering::Release);
        crate::vcpu::vrec()
            .pending
            .fetch_or(crate::abi::VIRQ_LINES, Ordering::Release);
    }

    /// Registers a nonblocking top-half callback.
    pub fn on_active<F: Fn(&TrapFrame) + Send + Sync + 'static>(&mut self, callback: F) {
        let id = NEXT_CALLBACK_ID.fetch_add(1, Ordering::Relaxed);
        let callback = Box::new(callback);
        let entry = &ENTRIES[self.num() as usize];
        // Allocate before taking the IRQ-disabling writer lock. Concurrent
        // registration can increase the required capacity, so retry cold setup.
        loop {
            let capacity = entry.callbacks.read().len() + 1;
            let mut storage = Vec::with_capacity(capacity);
            let mut callbacks = entry.callbacks.write();
            if storage.capacity() < callbacks.len() + 1 {
                drop(callbacks);
                continue;
            }
            storage.append(&mut callbacks);
            storage.push((id, callback));
            core::mem::swap(&mut *callbacks, &mut storage);
            drop(callbacks);
            break;
        }
        self.callbacks.push(id);
    }

    /// Returns whether this handle owns any callbacks.
    pub fn is_empty(&self) -> bool {
        self.callbacks.is_empty()
    }

    /// Virtual lines do not use hardware interrupt remapping.
    pub fn remapping_index(&self) -> Option<u16> {
        None
    }
}

impl Clone for IrqLine {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            callbacks: Vec::new(),
        }
    }
}

impl Drop for IrqLine {
    fn drop(&mut self) {
        for id in &self.callbacks {
            let removed = {
                let mut callbacks = ENTRIES[self.num() as usize].callbacks.write();
                let index = callbacks
                    .iter()
                    .position(|(candidate, _)| candidate == id)
                    .unwrap();
                callbacks.swap_remove(index)
            };
            // Callback destructors may acquire other locks; run them after unlocking.
            drop(removed);
        }
    }
}

pub(crate) fn dispatch() {
    let Some(words) = pending_words() else {
        return;
    };
    // Avoid both the allocator lock and a large stack snapshot for empty drains.
    if words.iter().all(|word| word.load(Ordering::Acquire) == 0) {
        crate::typed_io::run_cleanup();
        return;
    }
    let frame = TrapFrame::default();
    let mut cursor = 0;
    while cursor < IRQ_LINES {
        // Most dispatches contain one or two lines. Bounded stack batches also
        // handle a full bitset without allocation or a 256-entry initialization.
        let mut active: [Option<Arc<LineOwner>>; DISPATCH_BATCH] = [const { None }; DISPATCH_BATCH];
        capture_batch(words, &mut cursor, &mut active);
        // Virtual device IRQs have no hardware register frame.
        for handle in active.into_iter().flatten() {
            for (_, callback) in ENTRIES[handle.0 as usize].callbacks.read().iter() {
                callback(&frame);
            }
        }
    }
    crate::typed_io::run_cleanup();
}

fn capture_batch(
    words: &[AtomicU64; IRQ_PENDING_WORDS],
    cursor: &mut usize,
    active: &mut [Option<Arc<LineOwner>>; DISPATCH_BATCH],
) {
    let allocated = ALLOCATED.lock();
    let mut count = 0;
    while *cursor < IRQ_LINES && count < active.len() {
        let index = *cursor / WORD_BITS;
        let pending = words[index].load(Ordering::Acquire) & (u64::MAX << (*cursor % WORD_BITS));
        if pending == 0 {
            *cursor = (index + 1) * WORD_BITS;
            continue;
        }
        let bit = pending.trailing_zeros() as usize;
        let num = index * WORD_BITS + bit;
        // Clear and capture the current owner under the reuse lock.
        // Another vCPU may already have claimed this bit. A publication
        // after fetch_and survives for the next dispatch. Strong handles
        // prevent reuse until this batch has finished its callbacks.
        if words[index].fetch_and(!(1 << bit), Ordering::AcqRel) & (1 << bit) != 0 {
            active[count] = allocated.owners[num].as_ref().and_then(Weak::upgrade);
            count += 1;
        }
        *cursor = num + 1;
    }
}
