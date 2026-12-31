// SPDX-License-Identifier: MPL-2.0

//! Ordered BIO staging and zero-copy TypedIO block submission.

use alloc::{format, string::String, sync::Arc};
use core::{
    fmt,
    sync::atomic::{AtomicBool, AtomicU32, Ordering},
};

use aster_block::{
    BlockDevice, BlockDeviceMeta, MajorIdOwner, PartitionManager, SECTOR_SIZE,
    bio::{BioEnqueueError, BioSegment, BioStatus, BioType, SubmittedBio, SubmittedBioQueue},
};
use device_id::{DeviceId, MinorId};
use ostd::{
    irq::IrqLine,
    sync::{LocalIrqDisabled, SpinLock, WaitQueue},
    task::{Task, atomic_mode},
};
use typed_io::{Access, KletBuf, Queue, QueueOptions, TransferError};
use typed_io_protocols::block::{
    BlockConfig, BlockProtocol, BlockRequest, BlockStatus, MAX_SEGMENTS, Sector,
};

use crate::thread::kernel_thread::ThreadOptions;

#[path = "irq_drain.rs"]
mod irq_drain;
#[path = "block_limits.rs"]
mod limits;

/// Maximum number of requests awaiting a completion.
pub(super) const DEPTH: usize = 64;
/// Maximum requests submitted or completed per worker/IRQ pass.
pub(super) const WORK_BUDGET: usize = 64;
/// Retained buffer descriptors shared by all in-flight requests.
// Four average buffers per queue credit; larger scatter lists use backpressure.
const BUFFER_SLOTS: u32 = (DEPTH * 4) as u32;
/// Maximum covering pages per descriptor, including a partial first page.
const BUFFER_PAGES: u32 = typed_io::abi::MAX_BUFFER_PAGES;

static RUN_SELFTEST: AtomicBool = AtomicBool::new(false);
aster_cmdline::define_flag_param!("typedio.selftest", RUN_SELFTEST);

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
    // One atomic state serializes draining and records concurrent callbacks.
    // A contender marks PENDING on the same word that the owner releases.
    drain_state: irq_drain::DrainState,
    // Callback-free clone used to schedule another bounded drain.
    continuation: IrqLine,
    signal: Arc<Signal>,
}

struct Submission {
    staged: Staged,
    in_flight: [Option<BioPart>; DEPTH],
    // Reserves the head across preparation and the sleepable host call. This
    // is not a held spinlock: contenders append to staged instead of waiting.
    submitting: bool,
    // Detects capacity returned while the head is outside the state lock.
    capacity_changed: bool,
}

// Whole BIOs already own an intrusive node. Only the current head may split,
// so two fixed slots hold its retry and remainder ahead of later whole BIOs.
// Neither enqueue nor restoration grows storage beneath the submission lock.
struct Staged {
    bios: SubmittedBioQueue,
    head: [Option<BioPart>; 2],
}

impl Staged {
    fn new() -> Self {
        Self {
            bios: SubmittedBioQueue::new(),
            head: [None, None],
        }
    }

    fn is_empty(&self) -> bool {
        self.head[0].is_none() && self.bios.is_empty()
    }

    fn push_back(&mut self, part: BioPart) {
        let BioOwner::Whole(bio) = part.owner else {
            unreachable!("only newly enqueued BIOs join the tail");
        };
        self.bios.push_back(bio);
    }

    fn push_front(&mut self, part: BioPart) {
        assert!(self.head[1].is_none(), "only one head may be prepared");
        self.head[1] = self.head[0].take();
        self.head[0] = Some(part);
    }

    fn pop_front(&mut self) -> Option<BioPart> {
        if let Some(head) = self.head[0].take() {
            self.head[0] = self.head[1].take();
            return Some(head);
        }
        self.bios.pop_front().map(|bio| {
            let end = if bio.type_() == BioType::Flush {
                0
            } else {
                bio.segments().iter().map(|segment| segment.nbytes()).sum()
            };
            BioPart {
                owner: BioOwner::Whole(bio),
                offset: 0,
                end,
            }
        })
    }
}

impl Submission {
    fn reserve_head(&mut self) {
        self.submitting = true;
        self.capacity_changed = false;
    }
}

impl fmt::Debug for Disk {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Disk")
            .field("name", &self.name)
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

impl BlockDevice for Disk {
    fn enqueue(&self, bio: SubmittedBio) -> Result<(), BioEnqueueError> {
        self.validate(&bio)?;
        let end = if bio.type_() == BioType::Flush {
            0
        } else {
            bio.segments().iter().map(|s| s.nbytes()).sum()
        };
        let bio = BioPart {
            owner: BioOwner::Whole(bio),
            offset: 0,
            end,
        };
        // BIO submission is asynchronous and may occur under a caller's IRQ or
        // preemption guard (including page-cache callers). SUBMIT may sleep in
        // Linux even though it never waits for I/O. Test before our own lock.
        let can_submit = !atomic_mode::in_atomic_mode();
        let mut state = self.state.lock();
        let tag = state.in_flight.iter().position(Option::is_none);
        if can_submit
            && !state.submitting
            && state.staged.is_empty()
            && let Some(tag) = tag
        {
            // Reserving the head or appending below is the enqueue ordering point.
            state.reserve_head();
            drop(state);
            self.submit(bio, tag);
        } else {
            // Like other block drivers, staging is unbounded: callers treat a
            // refused BIO as an error, not as backpressure.
            state.staged.push_back(bio);
            let wake = !state.submitting && tag.is_some();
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
        // The target logical block size is a preference; the protocol addresses sectors.
        let length_matches_sectors =
            (end - start).checked_mul(SECTOR_SIZE as u64) == Some(bytes as u64);
        let segments_aligned = bio.segments().iter().all(|segment| {
            segment.nbytes().is_multiple_of(SECTOR_SIZE)
                && segment
                    .dma_slice()
                    .offset()
                    .start
                    .is_multiple_of(SECTOR_SIZE)
        });
        if !length_matches_sectors || !segments_aligned || !bytes.is_multiple_of(SECTOR_SIZE) {
            return Err(BioEnqueueError::Refused);
        }
        Ok(())
    }
}

pub(super) fn init() {
    let devices = match typed_io::discover::<BlockProtocol>() {
        Ok(devices) => devices,
        Err(error) => {
            ostd::error!("TypedIO block discovery failed: {:?}", error);
            return;
        }
    };
    if devices.is_empty() {
        return;
    }
    let major = match aster_block::allocate_major("typedio-blk") {
        Ok(major) => Arc::new(major),
        Err(error) => {
            ostd::error!("TypedIO block major allocation failed: {:?}", error);
            return;
        }
    };
    aster_block::bio::bio_segment_pool_init();
    for (index, device) in devices.into_iter().enumerate() {
        if let Err(error) = attach(index, device, &major) {
            ostd::error!("TypedIO block attachment {} failed: {:?}", index, error);
        }
    }
}

fn attach(
    index: usize,
    device: typed_io::Device<BlockProtocol>,
    major: &Arc<MajorIdOwner>,
) -> Result<(), typed_io::TransportError> {
    let config = device.config();
    if config.logical_block_size < SECTOR_SIZE as u32
        || !config.logical_block_size.is_power_of_two()
        || config.max_segments == 0
        || config.max_segments as usize > MAX_SEGMENTS
        || config.max_request_bytes < SECTOR_SIZE as u32
    {
        return Err(typed_io::TransportError(typed_io::abi::EINVAL));
    }
    let run_selftest = RUN_SELFTEST.load(Ordering::Relaxed);
    let options = QueueOptions {
        depth: DEPTH as u32,
        buffer_slots: BUFFER_SLOTS,
        max_buffer_pages: BUFFER_PAGES,
    };
    let queue = if run_selftest {
        super::selftest::run(&device);
        super::selftest::reopen(&device, options)
    } else {
        device.open_queue(options)?
    };
    let signal = Arc::new(Signal::new());
    let mut line = IrqLine::alloc().map_err(|_| typed_io::TransportError(typed_io::abi::ENOSPC))?;
    let disk = Arc::new(Disk {
        config: *config,
        name: format!("vd{}", (b'a' + index as u8) as char),
        id: DeviceId::new(
            major.get(),
            MinorId::new(index as u32 * aster_block::DEVICE_MINORS),
        ),
        _major: major.clone(),
        partitions: PartitionManager::new(),
        queue,
        state: SpinLock::new(Submission {
            staged: Staged::new(),
            in_flight: [const { None }; DEPTH],
            submitting: false,
            capacity_changed: false,
        }),
        drain_state: irq_drain::DrainState::new(),
        continuation: line.clone(),
        signal,
    });
    let weak = Arc::downgrade(&disk);
    line.on_active(move |_| {
        if let Some(disk) = weak.upgrade() {
            disk.handle_irq();
        }
    });
    disk.queue.bind_irq(&line)?;
    // Binding starts suppressed, including if the queue already has work.
    line.raise();
    ostd::info!(
        "TypedIO block {}: sectors={} logical={} read_only={}",
        disk.name,
        config.capacity_sectors,
        config.logical_block_size,
        config.read_only
    );
    aster_block::register(disk.clone())
        .map_err(|_| typed_io::TransportError(typed_io::abi::EIO))?;
    let worker_disk = disk.clone();
    ThreadOptions::new(move || run(worker_disk, line)).spawn();
    if run_selftest && !config.read_only {
        super::selftest::run_split_frontend(disk.as_ref(), config.flush_supported);
        if config.flush_supported {
            super::selftest::run_frontend(disk.as_ref());
        } else {
            ostd::console_println!(
                "TYPEDIO-BLOCK: SKIP atomic staging and flush barrier: flush unsupported"
            );
        }
    }
    Ok(())
}

// Only split BIOs allocate shared ownership. Each outstanding or staged part
// owns one reference; the last completed part completes the original BIO.
struct SplitBio {
    // The intrusive completion node is Send but not Sync. Only the final
    // reference removes it; preparation uses the immutable segment handles.
    bio: SpinLock<Option<SubmittedBio>, LocalIrqDisabled>,
    segments: alloc::vec::Vec<BioSegment>,
    kind: BioType,
    sector: u64,
    status: AtomicU32,
}

enum BioOwner {
    Whole(SubmittedBio),
    Split(Arc<SplitBio>),
}

struct BioPart {
    owner: BioOwner,
    offset: usize,
    end: usize,
}

impl BioPart {
    fn segments(&self) -> &[BioSegment] {
        match &self.owner {
            BioOwner::Whole(bio) => bio.segments(),
            BioOwner::Split(shared) => &shared.segments,
        }
    }

    fn type_(&self) -> BioType {
        match &self.owner {
            BioOwner::Whole(bio) => bio.type_(),
            BioOwner::Split(shared) => shared.kind,
        }
    }

    fn sector(&self) -> u64 {
        match &self.owner {
            BioOwner::Whole(bio) => bio.sid_range().start.to_raw() + bio.sid_offset(),
            BioOwner::Split(shared) => shared.sector,
        }
    }

    fn complete(self, status: BioStatus) {
        match self.owner {
            BioOwner::Whole(bio) => complete(bio, status),
            BioOwner::Split(shared) => {
                if status != BioStatus::Complete {
                    let _ = shared.status.compare_exchange(
                        BioStatus::Complete as u32,
                        status as u32,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                }
                // Unlike try_unwrap followed by drop, into_inner guarantees
                // exactly one concurrent finalizer receives the original BIO.
                if let Some(shared) = Arc::into_inner(shared) {
                    let status = BioStatus::try_from(shared.status.into_inner()).unwrap();
                    let bio = shared.bio.lock().take().unwrap();
                    complete(bio, status);
                }
            }
        }
    }

    fn split(self, bytes: usize) -> (Self, Option<Self>) {
        let total = self.end;
        if self.offset + bytes == total {
            return (self, None);
        }
        let shared = match self.owner {
            BioOwner::Whole(bio) => Arc::new(SplitBio {
                segments: bio.segments().to_vec(),
                kind: bio.type_(),
                sector: bio.sid_range().start.to_raw() + bio.sid_offset(),
                bio: SpinLock::new(Some(bio)),
                status: AtomicU32::new(BioStatus::Complete as u32),
            }),
            BioOwner::Split(shared) => shared,
        };
        let remainder = Self {
            owner: BioOwner::Split(shared.clone()),
            offset: self.offset + bytes,
            end: self.end,
        };
        (
            Self {
                owner: BioOwner::Split(shared),
                offset: self.offset,
                end: self.offset + bytes,
            },
            Some(remainder),
        )
    }
}

fn buffers<A: Access>(
    part: &BioPart,
    config: &BlockConfig,
) -> Result<(typed_io::BoundedVec<KletBuf<A>, MAX_SEGMENTS>, usize), TransferError> {
    let mut buffers = typed_io::BoundedVec::default();
    let mut skip = part.offset;
    let mut bytes = 0;
    // Sector alignment is the wire requirement, even for a larger preferred block.
    let budget =
        (config.max_request_bytes as usize / SECTOR_SIZE * SECTOR_SIZE).min(part.end - part.offset);
    for segment in part.segments() {
        if skip >= segment.nbytes() {
            skip -= segment.nbytes();
            continue;
        }
        let slice = segment.dma_slice();
        let mut offset = slice.offset().start + skip;
        skip = 0;
        while offset < slice.offset().end {
            if bytes == budget || buffers.len() == config.max_segments as usize {
                return Ok((buffers, bytes));
            }
            let mut len = limits::buffer_bytes(
                offset,
                slice.offset().end - offset,
                budget - bytes,
                ostd::mm::PAGE_SIZE,
                BUFFER_PAGES as usize,
            );
            let range = offset..offset + len;
            if part.type_() == BioType::Write {
                slice
                    .mem_obj()
                    .sync_to_device(range.clone())
                    .map_err(|_| TransferError::Invalid)?;
            }
            let (mut frames, mut range) = slice
                .mem_obj()
                .retained_range(range)
                .map_err(|_| TransferError::Invalid)?;
            // Pooled/arena backing can contribute another sub-page offset.
            // Use the actual retained range before enforcing the page limit.
            let covering_limit = BUFFER_PAGES as usize * ostd::mm::PAGE_SIZE - range.start;
            if len > covering_limit {
                len = covering_limit;
                (frames, range) = slice
                    .mem_obj()
                    .retained_range(offset..offset + len)
                    .map_err(|_| TransferError::Invalid)?;
            }
            buffers
                .push(KletBuf::from_owned_segment(frames, range)?)
                .map_err(|_| TransferError::Invalid)?;
            offset += len;
            bytes += len;
        }
    }
    Ok((buffers, bytes))
}

fn request(part: &BioPart, config: &BlockConfig) -> Result<(BlockRequest, usize), TransferError> {
    if part.type_() == BioType::Flush {
        return Ok((BlockRequest::Flush, 0));
    }
    let sector = Sector(
        part.sector()
            .checked_add((part.offset / SECTOR_SIZE) as u64)
            .ok_or(TransferError::Invalid)?,
    );
    match part.type_() {
        BioType::Read => {
            let (buffers, bytes) = buffers(part, config)?;
            Ok((BlockRequest::Read { sector, buffers }, bytes))
        }
        BioType::Write => {
            let (buffers, bytes) = buffers(part, config)?;
            Ok((BlockRequest::Write { sector, buffers }, bytes))
        }
        BioType::Flush => Ok((BlockRequest::Flush, 0)),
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
                if status == BioStatus::Complete {
                    status = BioStatus::IoError;
                }
            }
        }
    }
    bio.complete(status);
}

impl Disk {
    // The caller owns the submission reservation, but holds no spinlock.
    // Returns false on temporary pressure; the rejected head is restored first.
    fn submit(&self, bio: BioPart, tag: usize) -> bool {
        let prepared = if bio.type_() == BioType::Flush && !self.config.flush_supported {
            Err(BioStatus::NotSupported)
        } else {
            request(&bio, &self.config).map_err(|_| BioStatus::IoError)
        };
        let mut deferred_bio = None;
        let mut remainder = None;
        match prepared {
            Err(status) => bio.complete(status),
            Ok((message, bytes)) => {
                let (bio, rest) = bio.split(bytes);
                remainder = rest;
                // Publish before entering the host: an IRQ can consume this BIO
                // on another vCPU, or before try_submit returns on this vCPU.
                self.state.lock().in_flight[tag] = Some(bio);
                if let Err(error) = self
                    .queue
                    .try_submit(message, typed_io::RequestTag(tag as u64))
                {
                    let bio = self.state.lock().in_flight[tag].take().unwrap();
                    if error.error == TransferError::WouldBlock {
                        deferred_bio = Some(bio);
                    } else {
                        ostd::error!("TypedIO block submission failed: {:?}", error.error);
                        bio.complete(BioStatus::IoError);
                    }
                }
            }
        }
        let head_processed = deferred_bio.is_none();
        let mut state = self.state.lock();
        if let Some(bio) = remainder {
            state.staged.push_front(bio);
        }
        if let Some(bio) = deferred_bio {
            state.staged.push_front(bio);
        }
        state.submitting = false;
        // A completion can free capacity before a failed submit restores the
        // head. Its IRQ then saw no staged work; the capacity flag closes that
        // lost-wakeup window. Otherwise the next capacity IRQ retries the head.
        let wake = !state.staged.is_empty() && (head_processed || state.capacity_changed);
        drop(state);
        if wake {
            self.signal.notify();
        }
        head_processed
    }

    fn handle_irq(&self) {
        if !self.drain_state.begin() {
            return;
        }
        for _ in 0..WORK_BUDGET {
            let Some(done) = self.queue.try_pop_completion() else {
                break;
            };
            let bio = self
                .state
                .lock()
                .in_flight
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
            bio.complete(status);
        }
        // Clear coalesced causes and check both completions and returns in one
        // host transaction. None from POP does not mean all returns were drained.
        let armed = self.queue.acknowledge_and_rearm();
        let mut state = self.state.lock();
        state.capacity_changed = true;
        let wake = !state.staged.is_empty() && !state.submitting;
        drop(state);
        if self.drain_state.finish() || !armed {
            self.continuation.raise();
        }
        if wake {
            self.signal.notify();
        }
    }
}

// This handle owns the on_active callback. The callback-free continuation
// clone cannot keep it registered; retain the handle for the worker lifetime.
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
            let Some(tag) = state.in_flight.iter().position(Option::is_none) else {
                break;
            };
            let bio = state.staged.pop_front().unwrap();
            state.reserve_head();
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
