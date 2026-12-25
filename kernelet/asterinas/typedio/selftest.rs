// SPDX-License-Identifier: MPL-2.0
//! Transport regression probes enabled only by the dedicated block fixture command.
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use ostd::{
    irq::IrqLine,
    mm::{
        HasDaddr, HasPaddr, HasSize, PAGE_SIZE, Split,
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
    let start = ostd::time::now_ns();
    loop {
        queue.take_events();
        if let Some(done) = queue.try_pop_completion() {
            return done;
        }
        assert!(
            ostd::time::now_ns() - start < 5_000_000_000,
            "TYPEDIO-BLOCK: FAIL transport completion timeout"
        );
        Task::yield_now();
    }
}
fn reopen(device: &Device<BlockProtocol>, options: QueueOptions) -> Queue<BlockProtocol> {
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
                    ostd::time::now_ns() - start < 5_000_000_000,
                    "TYPEDIO-BLOCK: FAIL closed queue not retired: {:?}",
                    error
                );
                Task::yield_now();
            }
        }
    }
}

pub(super) fn run(device: &Device<BlockProtocol>) {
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
    drop(queue);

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
    let full = queue
        .try_submit(read(&tail), RequestTag(61))
        .expect_err("occupied slot reused");
    assert_eq!(
        full.error,
        TransferError::WouldBlock,
        "TYPEDIO-BLOCK: FAIL slot backpressure"
    );
    drop(full);
    assert!(finish(&queue).result.is_ok());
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

pub(super) fn open_after_tests(
    device: &Device<BlockProtocol>,
    options: QueueOptions,
) -> Queue<BlockProtocol> {
    reopen(device, options)
}
