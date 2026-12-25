// SPDX-License-Identifier: MPL-2.0
//! Instance-local IRQ lines. Callback removal synchronizes with dispatch.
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
static ENTRIES: [Entry; 256] = [const {
    Entry {
        callbacks: RwLock::new(Vec::new()),
    }
}; 256];
struct Allocator {
    used: [bool; 256],
    owners: [Option<Weak<Handle>>; 256],
}
static ALLOCATED: SpinLock<Allocator, LocalIrqDisabled> = SpinLock::new(Allocator {
    used: [false; 256],
    owners: [const { None }; 256],
});
static NEXT_CALLBACK: AtomicUsize = AtomicUsize::new(1);
static SHARED: AtomicUsize = AtomicUsize::new(0);
static CLEANUP: spin::Once<fn()> = spin::Once::new();

pub(crate) fn init_lines(address: usize) {
    SHARED.store(address, Ordering::Release);
}

/// Registers the trusted transport's bounded closed-queue cleanup callback.
/// It is called on device IRQs and timer ticks, independently of frontend routes.
pub fn register_transport_cleanup(callback: fn()) {
    CLEANUP.call_once(|| callback);
}

pub(crate) fn cleanup() {
    if let Some(callback) = CLEANUP.get() {
        callback();
    }
}

#[derive(Debug)]
struct Handle(u8);
impl Drop for Handle {
    fn drop(&mut self) {
        let mut allocated = ALLOCATED.lock();
        let address = SHARED.load(Ordering::Acquire);
        if address != 0 {
            // SAFETY: The boot record contains four aligned atomics for the image lifetime.
            let words = unsafe { &*(address as *const [AtomicU64; 4]) };
            words[self.0 as usize / 64].fetch_and(!(1 << (self.0 % 64)), Ordering::AcqRel);
        }
        allocated.used[self.0 as usize] = false;
        allocated.owners[self.0 as usize] = None;
    }
}

/// A virtual IRQ line. Clones share its number but own their callbacks separately.
///
/// Dropping a handle unregisters its callbacks and waits for current dispatch.
/// Do not remove a line's callbacks from inside a callback on that same line.
/// Device bindings must retain a clone until the host stops publishing that line.
#[derive(Debug)]
pub struct IrqLine {
    inner: Arc<Handle>,
    callbacks: Vec<usize>,
}
impl IrqLine {
    /// Allocates one of the instance's 256 line numbers.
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
        let inner = Arc::try_new(Handle(num)).map_err(|_| Error::NoMemory)?;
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
        let address = SHARED.load(Ordering::Acquire);
        assert!(address != 0, "virtual IRQ record is not initialized");
        // SAFETY: Boot retains four aligned shared atomic words until image teardown.
        let words = unsafe { &*(address as *const [AtomicU64; 4]) };
        words[self.num() as usize / 64].fetch_or(1 << (self.num() % 64), Ordering::Release);
        crate::vcpu::vrec()
            .pending
            .fetch_or(crate::abi::VIRQ_LINES, Ordering::Release);
    }
    /// Registers a nonblocking top-half callback.
    pub fn on_active<F: Fn(&TrapFrame) + Send + Sync + 'static>(&mut self, callback: F) {
        let id = NEXT_CALLBACK.fetch_add(1, Ordering::Relaxed);
        let callback = Box::new(callback);
        ENTRIES[self.num() as usize]
            .callbacks
            .write()
            .push((id, callback));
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
            drop(removed);
        }
    }
}

pub(crate) fn dispatch() {
    let address = SHARED.load(Ordering::Acquire);
    if address == 0 {
        return;
    }
    // SAFETY: Boot publishes an aligned shared record valid throughout execution.
    let words = unsafe { &*(address as *const [AtomicU64; 4]) };
    // Snapshot strong handles while excluding number reuse and clearing bits.
    // A dispatch snapshot therefore cannot invoke a later allocation's callbacks,
    // even if callback removal races dispatch on another vCPU.
    let mut active: [Option<Arc<Handle>>; 256] = [const { None }; 256];
    {
        let allocated = ALLOCATED.lock();
        for (index, word) in words.iter().enumerate() {
            let mut pending = word.swap(0, Ordering::AcqRel);
            while pending != 0 {
                let bit = pending.trailing_zeros() as usize;
                pending &= pending - 1;
                let num = index * 64 + bit;
                active[num] = allocated.owners[num].as_ref().and_then(Weak::upgrade);
            }
        }
    }
    // Virtual device IRQs have no hardware register frame.
    let frame = TrapFrame::default();
    for handle in active.into_iter().flatten() {
        for (_, callback) in ENTRIES[handle.0 as usize].callbacks.read().iter() {
            callback(&frame);
        }
    }
    cleanup();
}
