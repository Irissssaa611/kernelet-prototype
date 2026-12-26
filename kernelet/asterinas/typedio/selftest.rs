// SPDX-License-Identifier: MPL-2.0

//! Transport regression probes enabled by the typedio.selftest kernel flag.

const SELFTEST_TIMEOUT_NS: u64 = 5_000_000_000;

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::sync::atomic::{AtomicUsize, Ordering};

use aster_block::{
    BlockDevice,
    bio::{Bio, BioDirection, BioSegment, BioStatus, BioType},
    id::Sid,
};
use io_util::batch::IoBatch;
use ostd::{
    irq::IrqLine,
    mm::{
        HasDaddr, HasPaddr, HasSize, PAGE_SIZE, Split, VmIo,
        dma::{DmaCoherent, DmaStream, FromAndToDevice, FromDevice, ToDevice},
        io::util::HasVmReaderWriter,
    },
    task::Task,
};
use typed_io::{
    Device, KletBuf, Queue, QueueOptions, RequestError, RequestTag, TransferError, Writable,
};
use typed_io_protocols::block::{BlockProtocol, BlockRequest, BlockStatus, Sector};

fn options(depth: u32, slots: u32) -> QueueOptions {
    QueueOptions {
        depth,
        buffer_slots: slots,
        max_buffer_pages: 1,
    }
}

fn read(dma: &DmaStream<FromAndToDevice>) -> BlockRequest {
    BlockRequest::Read {
        sector: Sector(0),
        buffers: [KletBuf::<Writable>::new(dma, 0..PAGE_SIZE).unwrap()]
            .try_into()
            .ok()
            .unwrap(),
    }
}

fn finish(
    queue: &Queue<BlockProtocol>,
) -> typed_io::Completion<typed_io_protocols::block::BlockReply> {
    finish_with_events(queue).0
}

/// Waits for one completion and returns it with every event taken meanwhile.
///
/// A backend that completes asynchronously can return a buffer before it
/// publishes the completion, so the capacity event can precede the completion.
fn finish_with_events(
    queue: &Queue<BlockProtocol>,
) -> (
    typed_io::Completion<typed_io_protocols::block::BlockReply>,
    typed_io::image::QueueEvents,
) {
    let start = ostd::time::now_ns();
    let mut events = typed_io::image::QueueEvents::empty();
    loop {
        events |= queue.take_events();
        if let Some(done) = queue.try_pop_completion() {
            events |= queue.take_events();
            return (done, events);
        }
        assert!(
            ostd::time::now_ns() - start < SELFTEST_TIMEOUT_NS,
            "TYPEDIO-BLOCK: FAIL transport completion timeout"
        );
        Task::yield_now();
    }
}
pub(super) fn reopen(
    device: &Device<BlockProtocol>,
    options: QueueOptions,
) -> Queue<BlockProtocol> {
    let start = ostd::time::now_ns();
    loop {
        match device.open_queue(options) {
            Ok(queue) => return queue,
            Err(error) => {
                assert!(
                    matches!(error.0, typed_io::abi::EBUSY | typed_io::abi::ENOSPC),
                    "TYPEDIO-BLOCK: FAIL replacement queue: {:?}",
                    error
                );
                assert!(
                    ostd::time::now_ns() - start < SELFTEST_TIMEOUT_NS,
                    "TYPEDIO-BLOCK: FAIL closed queue not retired: {:?}",
                    error
                );
                Task::yield_now();
            }
        }
    }
}

// Keep the test's large locals out of the caller's frame.
#[inline(never)]
pub(super) fn run(device: &Device<BlockProtocol>) {
    let (dma, tail) = probe_dma_and_irq_lines();
    probe_admission(device, &dma, &tail);
    probe_slot_limits_and_retirement(device, dma, tail);
}

fn probe_dma_and_irq_lines() -> (DmaStream<FromAndToDevice>, DmaStream<FromAndToDevice>) {
    let dma = DmaStream::<FromAndToDevice>::alloc(2, false).unwrap();
    assert_eq!(
        dma.daddr(),
        dma.paddr(),
        "TYPEDIO-BLOCK: FAIL sandbox DMA address"
    );
    assert!(dma.sync_from_device(0..2 * PAGE_SIZE).is_ok());
    assert!(dma.sync_to_device(0..2 * PAGE_SIZE + 1).is_err());
    assert!(KletBuf::<Writable>::new(&dma, 0..0).is_err());
    assert!(KletBuf::<Writable>::new(&dma, 1..2 * PAGE_SIZE + 1).is_err());
    let retained = KletBuf::<Writable>::new(&dma, 512..PAGE_SIZE + 512).unwrap();
    assert_eq!(retained.len(), PAGE_SIZE);
    drop(retained);
    let owned = dma.segment().slice(&(0..PAGE_SIZE));
    let retained = KletBuf::<Writable>::from_owned_segment(owned, 512..1024).unwrap();
    assert_eq!(retained.len(), 512);
    drop(retained);
    assert!(KletBuf::<Writable>::from_owned_segment(dma.segment().clone(), 0..512).is_err());
    let (dma, tail) = dma.split(PAGE_SIZE);
    assert_eq!(tail.paddr(), dma.paddr() + PAGE_SIZE);
    assert_eq!(tail.size(), PAGE_SIZE);
    assert!(
        DmaStream::<ToDevice>::alloc(1, false)
            .unwrap()
            .reader()
            .is_err()
    );
    assert!(
        DmaStream::<FromDevice>::alloc_uninit(1, false)
            .unwrap()
            .writer()
            .is_err()
    );
    let coherent = DmaCoherent::alloc(1, false).unwrap();
    let coherent_buffer = KletBuf::<Writable>::from_coherent(&coherent, 512..1024).unwrap();
    drop(coherent);
    drop(coherent_buffer);
    let mut line = IrqLine::alloc().unwrap();
    let num = line.num();
    let calls = Arc::new(AtomicUsize::new(0));
    let callback_calls = calls.clone();
    line.on_active(move |_| {
        callback_calls.fetch_add(1, Ordering::Relaxed);
    });
    let clone = line.clone();
    assert!(clone.is_empty());
    let guard = ostd::irq::disable_local();
    line.raise();
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    drop(guard);
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "TYPEDIO-BLOCK: FAIL IRQ dispatch"
    );
    drop(line);
    clone.raise();
    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "TYPEDIO-BLOCK: FAIL callback removal"
    );
    assert!(IrqLine::alloc_specific(num).is_err());
    drop(clone);
    drop(IrqLine::alloc_specific(num).unwrap());
    ostd::console_println!("TYPEDIO-BLOCK: PASS DMA ranges directions retention and IRQ lifetime");

    (dma, tail)
}

fn probe_admission(
    device: &Device<BlockProtocol>,
    dma: &DmaStream<FromAndToDevice>,
    tail: &DmaStream<FromAndToDevice>,
) {
    let queue = device.open_queue(options(2, 2)).unwrap();
    queue.try_submit(read(&dma), RequestTag(1)).unwrap();
    let rejected = queue
        .try_submit(read(&dma), RequestTag(1))
        .expect_err("duplicate tag accepted");
    assert_eq!(
        rejected.error,
        TransferError::Invalid,
        "TYPEDIO-BLOCK: FAIL duplicate tag"
    );
    drop(rejected);
    // One free slot cannot encode two buffers. The first reservation must roll back.
    let partial = BlockRequest::Read {
        sector: Sector(0),
        buffers: [
            KletBuf::<Writable>::new(&dma, 0..PAGE_SIZE).unwrap(),
            KletBuf::<Writable>::new(&tail, 0..PAGE_SIZE).unwrap(),
        ]
        .try_into()
        .unwrap(),
    };
    assert_eq!(
        queue.try_submit(partial, RequestTag(2)).unwrap_err().error,
        TransferError::WouldBlock
    );
    queue.try_submit(read(&tail), RequestTag(2)).unwrap();
    let rejected = queue
        .try_submit(BlockRequest::Flush, RequestTag(3))
        .expect_err("credit overflow accepted");
    assert_eq!(
        rejected.error,
        TransferError::WouldBlock,
        "TYPEDIO-BLOCK: FAIL depth backpressure"
    );
    drop(rejected);
    for _ in 0..2 {
        let done = finish(&queue);
        assert!(done.result.is_ok(), "TYPEDIO-BLOCK: FAIL transport result");
    }
    // The failed encoding/admission must not leave a provisional slot behind.
    let id = queue.try_submit(read(&dma), RequestTag(4)).unwrap();
    let cancellation = queue.cancel(id);
    assert!(
        cancellation.is_ok()
            || cancellation == Err(typed_io::TransportError(typed_io::abi::ENOENT))
    );
    // A cancellation POP can save the completion locally. The original tag
    // remains unavailable until the frontend consumes that saved completion.
    assert_eq!(
        queue
            .try_submit(BlockRequest::Flush, RequestTag(4))
            .unwrap_err()
            .error,
        TransferError::Invalid
    );
    let done = finish(&queue);
    assert!(matches!(done.result, Ok(_) | Err(RequestError::Cancelled)));
    ostd::console_println!(
        "TYPEDIO-BLOCK: PASS rejection rollback credits cancellation and completion retention"
    );
    // A sector in the middle of a page remains valid on a 4 KiB target.
    // Exercise the actual transport, not merely capability construction.
    let subpage = || {
        [KletBuf::<Writable>::new(dma, 512..1024).unwrap()]
            .try_into()
            .unwrap()
    };
    queue
        .try_submit(
            BlockRequest::Read {
                sector: Sector(1),
                buffers: subpage(),
            },
            RequestTag(9),
        )
        .unwrap();
    assert_eq!(finish(&queue).result.unwrap().status, BlockStatus::Success);
    if !device.config().read_only {
        dma.segment().write_bytes(512, &[0xa5; 512]).unwrap();
        queue
            .try_submit(
                BlockRequest::Write {
                    sector: Sector(1),
                    buffers: [KletBuf::<typed_io::Readable>::new(dma, 512..1024).unwrap()]
                        .try_into()
                        .unwrap(),
                },
                RequestTag(10),
            )
            .unwrap();
        assert_eq!(finish(&queue).result.unwrap().status, BlockStatus::Success);
        dma.segment().write_bytes(512, &[0; 512]).unwrap();
        queue
            .try_submit(
                BlockRequest::Read {
                    sector: Sector(1),
                    buffers: subpage(),
                },
                RequestTag(11),
            )
            .unwrap();
        assert_eq!(finish(&queue).result.unwrap().status, BlockStatus::Success);
        let mut bytes = [0; 512];
        dma.segment().read_bytes(512, &mut bytes).unwrap();
        assert_eq!(bytes, [0xa5; 512]);
    }
    ostd::console_println!("TYPEDIO-BLOCK: PASS 512-byte subpage I/O");
    drop(queue);
}

fn probe_slot_limits_and_retirement(
    device: &Device<BlockProtocol>,
    dma: DmaStream<FromAndToDevice>,
    tail: DmaStream<FromAndToDevice>,
) {
    let queue = reopen(device, options(2, 1));
    let too_many = BlockRequest::Read {
        sector: Sector(0),
        buffers: [
            KletBuf::<Writable>::new(&dma, 0..PAGE_SIZE).unwrap(),
            KletBuf::<Writable>::new(&tail, 0..PAGE_SIZE).unwrap(),
        ]
        .try_into()
        .ok()
        .unwrap(),
    };
    let error = queue
        .try_submit(too_many, RequestTag(5))
        .expect_err("too many buffers accepted");
    assert_eq!(error.error, TransferError::Invalid);
    drop(error);
    let oversized = DmaStream::<FromAndToDevice>::alloc(2, false).unwrap();
    let too_large = BlockRequest::Read {
        sector: Sector(0),
        buffers: [KletBuf::<Writable>::new(&oversized, 0..2 * PAGE_SIZE).unwrap()]
            .try_into()
            .ok()
            .unwrap(),
    };
    assert_eq!(
        queue
            .try_submit(too_large, RequestTag(6))
            .err()
            .unwrap()
            .error,
        TransferError::Invalid
    );
    drop(oversized);
    queue.try_submit(read(&dma), RequestTag(60)).unwrap();
    queue.take_events();
    let full = queue
        .try_submit(read(&tail), RequestTag(61))
        .expect_err("occupied slot reused");
    assert_eq!(
        full.error,
        TransferError::WouldBlock,
        "TYPEDIO-BLOCK: FAIL slot backpressure"
    );
    drop(full);
    assert!(
        !queue
            .take_events()
            .contains(typed_io::image::QueueEvents::CAPACITY_AVAILABLE),
        "TYPEDIO-BLOCK: FAIL failed admission published capacity"
    );
    let (done, events) = finish_with_events(&queue);
    assert!(done.result.is_ok());
    assert!(
        events.contains(typed_io::image::QueueEvents::CAPACITY_AVAILABLE),
        "TYPEDIO-BLOCK: FAIL returned slot did not publish capacity"
    );
    // Borrowed DMA owners disappear before acceptance; only the capability and
    // then the queue slot retain these frames. Close without draining any records.
    let message = read(&dma);
    drop(dma);
    queue.try_submit(message, RequestTag(7)).unwrap();
    drop(queue);
    let replacement = reopen(device, options(1, 1));
    replacement
        .try_submit(BlockRequest::Flush, RequestTag(8))
        .unwrap();
    let done = finish(&replacement);
    assert!(done.result.is_ok_and(|reply| matches!(
        reply.status,
        BlockStatus::Success | BlockStatus::Unsupported
    )));
    drop(replacement);
    ostd::console_println!(
        "TYPEDIO-BLOCK: PASS slot limits and closed-queue asynchronous retirement"
    );
}

/// Forces atomic-context staging and then submits a barrier from task context.
/// This uses more BIOs than the pending table and IRQ budget, on disjoint pages.
// Keep the test's large locals out of the caller's frame.
#[inline(never)]
pub(super) fn run_frontend(disk: &dyn BlockDevice) {
    // Exceed both service budgets and the former 256-entry staging limit.
    const COUNT: usize = 256 + super::block::DEPTH + super::block::WORK_BUDGET;
    let mut writes = Vec::with_capacity(COUNT);
    for index in 0..COUNT {
        let segment = BioSegment::alloc(1, BioDirection::ToDevice);
        segment.write_bytes(0, &[index as u8; PAGE_SIZE]).unwrap();
        writes.push(Bio::new(
            BioType::Write,
            Sid::from_offset(index * PAGE_SIZE),
            vec![segment],
            None,
        ));
    }
    let mut batch = IoBatch::with_capacity(COUNT);
    // Both guards must select staging. A second vCPU may drain concurrently.
    let preempt = ostd::task::disable_preempt();
    let mut writes = writes.into_iter();
    for bio in writes.by_ref().take(COUNT / 2) {
        bio.submit(disk, &mut batch).unwrap();
    }
    let irq = ostd::irq::disable_local();
    for bio in writes {
        bio.submit(disk, &mut batch).unwrap();
    }
    drop(irq);
    drop(preempt);
    // Do not wait for the writes before accepting the flush. It must stay
    // behind any staged head, including a head temporarily outside the lock.
    assert_eq!(
        Bio::new(BioType::Flush, Sid::from_offset(0), vec![], None)
            .submit_and_wait(disk)
            .unwrap(),
        BioStatus::Complete
    );
    for index in 0..COUNT {
        let segment = BioSegment::alloc(1, BioDirection::FromDevice);
        assert_eq!(
            Bio::new(
                BioType::Read,
                Sid::from_offset(index * PAGE_SIZE),
                vec![segment.clone()],
                None
            )
            .submit_and_wait(disk)
            .unwrap(),
            BioStatus::Complete
        );
        let mut bytes = [0; PAGE_SIZE];
        segment.read_bytes(0, &mut bytes).unwrap();
        assert_eq!(bytes, [index as u8; PAGE_SIZE]);
    }
    batch.wait_all().unwrap();
    ostd::console_println!(
        "TYPEDIO-BLOCK: PASS atomic staging, flush barrier and IRQ continuation"
    );
}

/// Exceeds the per-request byte and segment limits, then verifies the data
/// after an immediately submitted flush (or after completion without flush).
pub(super) fn run_split_frontend(disk: &dyn BlockDevice, flush: bool) {
    for (segments, pages) in [(1, 257), (33, 1)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let on_complete = calls.clone();
        let mut buffers = Vec::with_capacity(segments);
        for index in 0..segments {
            let segment = BioSegment::alloc(pages, BioDirection::ToDevice);
            for page in 0..pages {
                segment
                    .write_bytes(page * PAGE_SIZE, &[(index + page) as u8; PAGE_SIZE])
                    .unwrap();
            }
            buffers.push(segment);
        }
        let mut batch = IoBatch::with_capacity(1);
        Bio::new(
            BioType::Write,
            Sid::from_offset(0),
            buffers,
            Some(Box::new(move |status| {
                assert_eq!(status, BioStatus::Complete);
                on_complete.fetch_add(1, Ordering::Relaxed);
            })),
        )
        .submit(disk, &mut batch)
        .unwrap();
        if flush {
            assert_eq!(
                Bio::new(BioType::Flush, Sid::from_offset(0), vec![], None)
                    .submit_and_wait(disk)
                    .unwrap(),
                BioStatus::Complete
            );
        }
        batch.wait_all().unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let buffers: Vec<_> = (0..segments)
            .map(|_| BioSegment::alloc(pages, BioDirection::FromDevice))
            .collect();
        assert_eq!(
            Bio::new(BioType::Read, Sid::from_offset(0), buffers.clone(), None)
                .submit_and_wait(disk)
                .unwrap(),
            BioStatus::Complete
        );
        for (index, segment) in buffers.iter().enumerate() {
            for page in 0..pages {
                let mut bytes = [0; PAGE_SIZE];
                segment.read_bytes(page * PAGE_SIZE, &mut bytes).unwrap();
                assert_eq!(bytes, [(index + page) as u8; PAGE_SIZE]);
            }
        }
    }
    ostd::console_println!(
        "TYPEDIO-BLOCK: PASS split BIO byte and segment limits with single completion"
    );
}
