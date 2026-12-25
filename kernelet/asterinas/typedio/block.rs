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
    task::Task,
};
use typed_io::{Access, KletBuf, Queue, QueueOptions, TransferError};
use typed_io_protocols::block::{
    BlockConfig, BlockProtocol, BlockRequest, BlockStatus, MAX_SEGMENTS, Sector,
};

use crate::thread::kernel_thread::ThreadOptions;

const DEPTH: usize = 64;
const STAGED: usize = 256;
const WORK_BUDGET: usize = 64;

struct Signal {
    pending: AtomicBool,
    wait: WaitQueue,
}
impl Signal {
    fn new() -> Self {
        Self {
            pending: AtomicBool::new(true),
            wait: WaitQueue::new(),
        }
    }
    fn notify(&self) {
        self.pending.store(true, Ordering::Release);
        self.wait.wake_one();
    }
}
struct Disk {
    config: BlockConfig,
    name: String,
    id: DeviceId,
    _major: Arc<MajorIdOwner>,
    partitions: PartitionManager,
    staged: SpinLock<VecDeque<SubmittedBio>, LocalIrqDisabled>,
    signal: Arc<Signal>,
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
        let mut staged = self.staged.lock();
        if staged.len() == STAGED {
            return Err(BioEnqueueError::IsFull);
        }
        // This insertion is the ordering point for all successful enqueues.
        staged.push_back(bio);
        drop(staged);
        self.signal.notify();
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
        let irq_signal = signal.clone();
        line.on_active(move |_| irq_signal.notify());
        queue
            .bind_irq(&line)
            .expect("TypedIO block IRQ bind failed");
        let mut staged = VecDeque::new();
        staged
            .try_reserve_exact(STAGED)
            .expect("TypedIO block staging allocation failed");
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
            staged: SpinLock::new(staged),
            signal,
        });
        ostd::info!(
            "TypedIO block {}: sectors={} logical={} read_only={}",
            disk.name,
            config.capacity_sectors,
            config.logical_block_size,
            config.read_only
        );
        aster_block::register(disk.clone()).expect("TypedIO block registration failed");
        ThreadOptions::new(move || run(disk, queue, line)).spawn();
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
            .push(KletBuf::from_segment(&frames, range)?)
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

fn run(disk: Arc<Disk>, queue: Queue<BlockProtocol>, _line: IrqLine) {
    let mut pending: [Option<SubmittedBio>; DEPTH] = [const { None }; DEPTH];
    let mut retry = None;
    loop {
        disk.signal.wait.wait_until(|| {
            disk.signal
                .pending
                .swap(false, Ordering::AcqRel)
                .then_some(())
        });
        queue.take_events();
        let mut budget = WORK_BUDGET;
        while budget != 0 {
            let Some(done) = queue.try_pop_completion() else {
                break;
            };
            let bio = pending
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
            complete(bio, status);
            budget -= 1;
        }
        while budget != 0 {
            let Some(tag) = pending.iter().position(Option::is_none) else {
                break;
            };
            let Some(bio) = retry.take().or_else(|| disk.staged.lock().pop_front()) else {
                break;
            };
            if bio.type_() == BioType::Flush && !disk.config.flush_supported {
                complete(bio, BioStatus::NotSupported);
                budget -= 1;
                continue;
            }
            let message = match request(&bio) {
                Ok(request) => request,
                Err(error) => {
                    ostd::error!("TypedIO block preparation failed: {:?}", error);
                    complete(bio, BioStatus::IoError);
                    budget -= 1;
                    continue;
                }
            };
            pending[tag] = Some(bio);
            match queue.try_submit(message, typed_io::RequestTag(tag as u64)) {
                Ok(_) => (),
                Err(error) if error.error == TransferError::WouldBlock => {
                    retry = pending[tag].take();
                    // Keep this head BIO ahead of every later staged BIO, including flushes.
                    break;
                }
                Err(error) => {
                    ostd::error!("TypedIO block submission failed: {:?}", error.error);
                    complete(pending[tag].take().unwrap(), BioStatus::IoError);
                }
            }
            budget -= 1;
        }
        if budget == 0 || !queue.rearm_irq() {
            disk.signal.notify();
            Task::yield_now();
        }
    }
}
