// SPDX-License-Identifier: MPL-2.0
//! Ordered BIO staging and zero-copy TypedIO block submission.
use alloc::{collections::VecDeque, format, string::String, sync::Arc};
use core::{
    fmt,
    sync::atomic::{AtomicBool, Ordering},
};

use aster_block::{
    BlockDevice, BlockDeviceMeta, MajorIdOwner, PartitionManager,
    bio::{BioEnqueueError, BioStatus, BioType, SubmittedBio},
};
use device_id::{DeviceId, MinorId};
use ostd::{
    irq::IrqLine,
    sync::{LocalIrqDisabled, SpinLock, WaitQueue},
    task::{Task, atomic_mode::in_atomic_mode},
};
use typed_io::{Access, KletBuf, Queue, QueueOptions, TransferError};
use typed_io_protocols::block::{
    BlockConfig, BlockProtocol, BlockRequest, BlockStatus, MAX_SEGMENTS, Sector,
};

use crate::thread::kernel_thread::ThreadOptions;

const DEPTH: usize = 64;
const WORK_BUDGET: usize = 64;

struct Signal {
    pending: AtomicBool,
    wait: WaitQueue,
}
impl Signal {
    fn new() -> Self {
        Self {
            pending: AtomicBool::new(false),
            wait: WaitQueue::new(),
        }
    }
    fn notify(&self) {
        if !self.pending.swap(true, Ordering::AcqRel) {
            self.wait.wake_one();
        }
    }
}
struct Disk {
    config: BlockConfig,
    name: String,
    id: DeviceId,
    _major: Arc<MajorIdOwner>,
    partitions: PartitionManager,
    queue: Queue<BlockProtocol>,
    state: SpinLock<Submission, LocalIrqDisabled>,
    draining: SpinLock<(), LocalIrqDisabled>,
    irq_pending: AtomicBool,
    continuation: IrqLine,
    signal: Arc<Signal>,
}

struct Submission {
    staged: VecDeque<SubmittedBio>,
    pending: [Option<SubmittedBio>; DEPTH],
    // Reserves the head across preparation and the sleepable host call. This
    // is not a held spinlock: contenders append to staged instead of waiting.
    submitting: bool,
    // Detects capacity returned while the head is outside the state lock.
    capacity_changed: bool,
}
impl fmt::Debug for Disk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedIoBlock")
            .field("name", &self.name)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}
impl BlockDevice for Disk {
    fn enqueue(&self, bio: SubmittedBio) -> Result<(), BioEnqueueError> {
        self.validate(&bio)?;
        // BIO submission is asynchronous and may occur under a caller's IRQ or
        // preemption guard (including page-cache callers). SUBMIT may sleep in
        // Linux even though it never waits for I/O. Test before our own lock.
        let can_submit = !in_atomic_mode();
        let mut state = self.state.lock();
        let tag = state.pending.iter().position(Option::is_none);
        if can_submit
            && !state.submitting
            && state.staged.is_empty()
            && let Some(tag) = tag
        {
            // Reserving the head or appending below is the enqueue ordering point.
            state.submitting = true;
            state.capacity_changed = false;
            drop(state);
            self.submit(bio, tag);
        } else {
            // Like other block drivers, staging is unbounded: callers treat a
            // refused BIO as an error, not as backpressure.
            state.staged.push_back(bio);
            let wake = !state.submitting;
            drop(state);
            if wake {
                self.signal.notify();
            }
        }
        Ok(())
    }
    fn metadata(&self) -> BlockDeviceMeta {
        BlockDeviceMeta {
            max_nr_segments_per_bio: self.config.max_segments as usize,
            nr_sectors: self.config.capacity_sectors as usize,
        }
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn id(&self) -> DeviceId {
        self.id
    }
    fn partition_manager(&self) -> Option<&PartitionManager> {
        Some(&self.partitions)
    }
}
impl Disk {
    fn validate(&self, bio: &SubmittedBio) -> Result<(), BioEnqueueError> {
        if bio.type_() == BioType::Flush {
            return Ok(());
        }
        if bio.type_() == BioType::Write && self.config.read_only {
            return Err(BioEnqueueError::Refused);
        }
        if bio.segments().is_empty() {
            return Err(BioEnqueueError::Refused);
        }
        if bio.segments().len() > self.config.max_segments as usize {
            return Err(BioEnqueueError::TooBig);
        }
        let start = bio
            .sid_range()
            .start
            .to_raw()
            .checked_add(bio.sid_offset())
            .ok_or(BioEnqueueError::Refused)?;
        let end = bio
            .sid_range()
            .end
            .to_raw()
            .checked_add(bio.sid_offset())
            .ok_or(BioEnqueueError::Refused)?;
        if end < start || end > self.config.capacity_sectors {
            return Err(BioEnqueueError::Refused);
        }
        let bytes = bio
            .segments()
            .iter()
            .try_fold(0usize, |sum, segment| sum.checked_add(segment.nbytes()))
            .ok_or(BioEnqueueError::TooBig)?;
        if bytes > self.config.max_request_bytes as usize {
            return Err(BioEnqueueError::TooBig);
        }
        let logical = self.config.logical_block_size as usize;
        if (end - start).checked_mul(512) != Some(bytes as u64)
            || !start.is_multiple_of((logical / 512) as u64)
            || !bytes.is_multiple_of(logical)
            || bio.segments().iter().any(|segment| {
                !segment.nbytes().is_multiple_of(logical)
                    || !segment.dma_slice().offset().start.is_multiple_of(logical)
            })
        {
            return Err(BioEnqueueError::Refused);
        }
        Ok(())
    }
}

pub(super) fn init() {
    let devices = typed_io::discover::<BlockProtocol>().expect("TypedIO block discovery failed");
    if devices.is_empty() {
        return;
    }
    let major =
        Arc::new(aster_block::allocate_major("typedio-blk").expect("TypedIO block major allocation failed"));
    aster_block::bio::bio_segment_pool_init();
    for (index, device) in devices.into_iter().enumerate() {
        let config = device.config();
        assert!(
            config.logical_block_size >= 512
                && config.logical_block_size.is_power_of_two()
                && config.logical_block_size <= ostd::mm::PAGE_SIZE as u32
                && config.max_segments > 0
                && config.max_segments as usize <= MAX_SEGMENTS
                && config.max_request_bytes >= config.logical_block_size,
            "unsupported TypedIO block geometry"
        );
        let options = QueueOptions {
            depth: DEPTH as u32,
            buffer_slots: 256,
            max_buffer_pages: 256,
        };
        let queue = if ostd::boot::boot_info()
            .kernel_cmdline
            .contains("typedio-block")
        {
            super::selftest::run(&device);
            super::selftest::open_after_tests(&device, options)
        } else {
            device
                .open_queue(options)
                .expect("TypedIO block queue open failed")
        };
        let signal = Arc::new(Signal::new());
        let mut line = IrqLine::alloc().expect("TypedIO block IRQ allocation failed");
        let disk = Arc::new(Disk {
            config: BlockConfig {
                capacity_sectors: config.capacity_sectors,
                logical_block_size: config.logical_block_size,
                max_segments: config.max_segments,
                max_request_bytes: config.max_request_bytes,
                read_only: config.read_only,
                flush_supported: config.flush_supported,
            },
            name: format!("vd{}", (b'a' + index as u8) as char),
            id: DeviceId::new(
                major.get(),
                MinorId::new(index as u32 * aster_block::DEVICE_MINORS),
            ),
            _major: major.clone(),
            partitions: PartitionManager::new(),
            queue,
            state: SpinLock::new(Submission {
                staged: VecDeque::new(),
                pending: [const { None }; DEPTH],
                submitting: false,
                capacity_changed: false,
            }),
            draining: SpinLock::new(()),
            irq_pending: AtomicBool::new(false),
            continuation: line.clone(),
            signal,
        });
        let weak = Arc::downgrade(&disk);
        line.on_active(move |_| {
            if let Some(disk) = weak.upgrade() {
                disk.handle_irq();
            }
        });
        disk.queue
            .bind_irq(&line)
            .expect("TypedIO block IRQ bind failed");
        // Binding starts suppressed, including if the queue already has work.
        line.raise();
        ostd::info!(
            "TypedIO block {}: sectors={} logical={} read_only={}",
            disk.name,
            config.capacity_sectors,
            config.logical_block_size,
            config.read_only
        );
        aster_block::register(disk.clone()).expect("TypedIO block registration failed");
        let worker_disk = disk.clone();
        ThreadOptions::new(move || run(worker_disk, line)).spawn();
        if ostd::boot::boot_info()
            .kernel_cmdline
            .contains("typedio-block")
            && !config.read_only
            && config.flush_supported
        {
            super::selftest::run_frontend(disk.as_ref());
        }
    }
}

fn buffers<A: Access>(
    bio: &SubmittedBio,
) -> Result<typed_io::BoundedVec<KletBuf<A>, MAX_SEGMENTS>, TransferError> {
    let mut buffers = typed_io::BoundedVec::default();
    for segment in bio.segments() {
        let slice = segment.dma_slice();
        let (frames, range) = slice
            .mem_obj()
            .retained_range(slice.offset().clone())
            .map_err(|_| TransferError::Invalid)?;
        buffers
            .push(KletBuf::from_owned_segment(frames, range)?)
            .map_err(|_| TransferError::Invalid)?;
    }
    Ok(buffers)
}
fn request(bio: &SubmittedBio) -> Result<BlockRequest, TransferError> {
    let sector = Sector(
        bio.sid_range()
            .start
            .to_raw()
            .checked_add(bio.sid_offset())
            .ok_or(TransferError::Invalid)?,
    );
    match bio.type_() {
        BioType::Read => Ok(BlockRequest::Read {
            sector,
            buffers: buffers(bio)?,
        }),
        BioType::Write => {
            for segment in bio.segments() {
                let slice = segment.dma_slice();
                slice
                    .mem_obj()
                    .sync_to_device(slice.offset().clone())
                    .map_err(|_| TransferError::Invalid)?;
            }
            Ok(BlockRequest::Write {
                sector,
                buffers: buffers(bio)?,
            })
        }
        BioType::Flush => Ok(BlockRequest::Flush),
    }
}
fn complete(bio: SubmittedBio, mut status: BioStatus) {
    if bio.type_() == BioType::Read {
        for segment in bio.segments() {
            let slice = segment.dma_slice();
            if slice
                .mem_obj()
                .sync_from_device(slice.offset().clone())
                .is_err()
            {
                status = BioStatus::IoError;
            }
        }
    }
    bio.complete(status);
}

impl Disk {
    // The caller owns the submission reservation, but holds no spinlock.
    // Returns false on temporary pressure; the rejected head is restored first.
    fn submit(&self, bio: SubmittedBio, tag: usize) -> bool {
        let prepared = if bio.type_() == BioType::Flush && !self.config.flush_supported {
            Err(BioStatus::NotSupported)
        } else {
            request(&bio).map_err(|_| BioStatus::IoError)
        };
        let mut retry = None;
        match prepared {
            Err(status) => complete(bio, status),
            Ok(message) => {
                // Publish before entering the host: an IRQ can consume this BIO
                // on another vCPU, or before try_submit returns on this vCPU.
                self.state.lock().pending[tag] = Some(bio);
                if let Err(error) = self
                    .queue
                    .try_submit(message, typed_io::RequestTag(tag as u64))
                {
                    let bio = self.state.lock().pending[tag].take().unwrap();
                    if error.error == TransferError::WouldBlock {
                        retry = Some(bio);
                    } else {
                        ostd::error!("TypedIO block submission failed: {:?}", error.error);
                        complete(bio, BioStatus::IoError);
                    }
                }
            }
        }
        let submitted = retry.is_none();
        let mut state = self.state.lock();
        if let Some(bio) = retry {
            state.staged.push_front(bio);
        }
        state.submitting = false;
        // A completion can free capacity before a failed submit restores the
        // head. Its IRQ then saw no staged work; the capacity flag closes that
        // lost-wakeup window. Otherwise the next capacity IRQ retries the head.
        let wake = !state.staged.is_empty() && (submitted || state.capacity_changed);
        drop(state);
        if wake {
            self.signal.notify();
        }
        submitted
    }

    fn handle_irq(&self) {
        // A line can be dispatched concurrently on different vCPUs. The owner
        // may already have rearmed when a contender arrives. Publish before
        // trying the lock so the owner cannot miss that contender at unlock.
        self.irq_pending.store(true, Ordering::Release);
        let Some(draining) = self.draining.try_lock() else {
            return;
        };
        self.irq_pending.store(false, Ordering::Release);
        // Publication already suppresses host delivery. A stale callback may
        // race an armed source, but the reservation above preserves its prompt.
        // Acknowledge causes with the final rearm instead of a separate service.
        for _ in 0..WORK_BUDGET {
            let Some(done) = self.queue.try_pop_completion() else {
                break;
            };
            let bio = self
                .state
                .lock()
                .pending
                .get_mut(done.tag.0 as usize)
                .and_then(Option::take)
                .expect("TypedIO completion has no pending BIO");
            let status = match done.result {
                Ok(reply) => match reply.status {
                    BlockStatus::Success => BioStatus::Complete,
                    BlockStatus::Unsupported => BioStatus::NotSupported,
                    BlockStatus::NoSpace => BioStatus::NoSpace,
                    _ => BioStatus::IoError,
                },
                Err(_) => BioStatus::IoError,
            };
            // Queue and pending locks are released. DMA sync only checks ranges;
            // complete links the preallocated BIO node into the block softirq.
            complete(bio, status);
        }
        // Clear coalesced causes and check both completions and returns in one
        // host transaction. None from POP does not mean all returns were drained.
        let armed = self.queue.take_events_and_rearm();
        let mut state = self.state.lock();
        state.capacity_changed = true;
        let wake = !state.staged.is_empty() && !state.submitting;
        drop(state);
        drop(draining);
        if self.irq_pending.swap(false, Ordering::AcqRel) || !armed {
            self.continuation.raise();
        }
        if wake {
            self.signal.notify();
        }
    }
}

fn run(disk: Arc<Disk>, _line: IrqLine) {
    loop {
        disk.signal.wait.wait_until(|| {
            disk.signal
                .pending
                .swap(false, Ordering::AcqRel)
                .then_some(())
        });
        for _ in 0..WORK_BUDGET {
            let mut state = disk.state.lock();
            if state.submitting || state.staged.is_empty() {
                break;
            }
            let Some(tag) = state.pending.iter().position(Option::is_none) else {
                break;
            };
            let bio = state.staged.pop_front().unwrap();
            state.submitting = true;
            state.capacity_changed = false;
            drop(state);
            if !disk.submit(bio, tag) {
                break;
            }
        }
        // Successful submissions with remaining staged work set the signal.
        // A full queue sleeps until its IRQ frees capacity; no polling worker.
        if disk.signal.pending.load(Ordering::Acquire) {
            Task::yield_now();
        }
    }
}
