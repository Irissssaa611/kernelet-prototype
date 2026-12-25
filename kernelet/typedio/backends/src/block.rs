// SPDX-License-Identifier: MPL-2.0
//! File-backed block policy and an IRQ-safe, allocation-free flush sequencer.
use alloc::{collections::VecDeque, sync::Arc};

use typed_io::{
    Access, KletBuf, RequestError, abi,
    host::{
        AcceptedRequest, Attachment, Backend, Caller, Completer, SpinLock,
        block_target::{BlockTarget, Completion, PreparedIo, TargetStatus},
    },
};
use typed_io_protocols::block::*;

pub const DEVICE_BLOCK: u32 = 1;

pub struct BlockBackend {
    target: BlockTarget,
    config: BlockConfig,
    shared: Arc<Shared>,
}
struct Shared {
    state: SpinLock<Sequence<PreparedIo>>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Read,
    Write,
    Flush,
}
/// The only queue admits at most MAX_DEPTH requests. Reserving that many entries
/// at attach makes insertion and all callback continuations allocation-free.
struct Sequence<T> {
    writes: usize,
    flushing: bool,
    detached: bool,
    waiting: VecDeque<(Kind, T)>,
}
impl<T> Sequence<T> {
    fn new() -> Result<Self, i32> {
        let mut waiting = VecDeque::new();
        waiting
            .try_reserve_exact(abi::MAX_DEPTH as usize)
            .map_err(|_| abi::ENOMEM)?;
        Ok(Self {
            writes: 0,
            flushing: false,
            detached: false,
            waiting,
        })
    }
    fn ready(&self, kind: Kind) -> bool {
        !self.flushing && (kind != Kind::Flush || self.writes == 0)
    }
    fn started(&mut self, kind: Kind) {
        match kind {
            Kind::Write => self.writes += 1,
            Kind::Flush => self.flushing = true,
            Kind::Read => (),
        }
    }
    fn admit(&mut self, kind: Kind, io: T) -> Option<T> {
        if self.waiting.is_empty() && self.ready(kind) {
            self.started(kind);
            Some(io)
        } else {
            // Outstanding requests, including the one being admitted, are
            // bounded by the framework's single-queue completion credits.
            debug_assert!(self.waiting.len() < abi::MAX_DEPTH as usize);
            self.waiting.push_back((kind, io));
            None
        }
    }
    fn ended(&mut self, kind: Kind) {
        match kind {
            Kind::Write => self.writes -= 1,
            Kind::Flush => self.flushing = false,
            Kind::Read => (),
        }
    }
    fn next(&mut self) -> Option<T> {
        let &(kind, _) = self.waiting.front()?;
        if !self.ready(kind) {
            return None;
        }
        let (_, io) = self.waiting.pop_front()?;
        self.started(kind);
        Some(io)
    }
}
impl BlockBackend {
    pub fn attachment(id: u32, flags: u32, fd: u64) -> Result<Attachment, i32> {
        if flags & !1 != 0 {
            return Err(abi::EINVAL);
        }
        let target =
            BlockTarget::open(i32::try_from(fd).map_err(|_| abi::EINVAL)?, flags & 1 != 0)?;
        let config = Self::config(&target);
        let backend = Self {
            config: Self::config(&target),
            target,
            shared: Arc::try_new(Shared {
                state: SpinLock::new(Sequence::new()?).map_err(|error| error.errno())?,
            })
            .map_err(|_| abi::ENOMEM)?,
        };
        Attachment::new::<BlockProtocol, _>(id, backend, config, 1)
    }
    fn config(target: &BlockTarget) -> BlockConfig {
        BlockConfig {
            capacity_sectors: target.capacity_bytes() / SECTOR_SIZE as u64,
            logical_block_size: target.logical_block_size(),
            max_segments: MAX_SEGMENTS as u32,
            max_request_bytes: MAX_REQUEST_BYTES,
            read_only: target.read_only(),
            flush_supported: target.flush_supported(),
        }
    }
    fn range<A: Access>(
        config: &BlockConfig,
        sector: Sector,
        buffers: &[KletBuf<A>],
    ) -> Result<u64, BlockStatus> {
        validate_range(config, sector, buffers.iter().map(KletBuf::len))
    }
    fn validate(config: &BlockConfig, request: &BlockRequest) -> Result<(Kind, u64), BlockStatus> {
        match request {
            BlockRequest::Read { sector, buffers } => {
                Ok((Kind::Read, Self::range(config, *sector, buffers)?))
            }
            BlockRequest::Write { sector, buffers } => {
                if config.read_only {
                    return Err(BlockStatus::ReadOnly);
                }
                Ok((Kind::Write, Self::range(config, *sector, buffers)?))
            }
            BlockRequest::Flush => {
                if !config.flush_supported {
                    return Err(BlockStatus::Unsupported);
                }
                Ok((Kind::Flush, 0))
            }
        }
    }
}
fn validate_range(
    config: &BlockConfig,
    sector: Sector,
    lengths: impl ExactSizeIterator<Item = usize>,
) -> Result<u64, BlockStatus> {
    if lengths.len() == 0 || lengths.len() > config.max_segments as usize {
        return Err(BlockStatus::Invalid);
    }
    let offset = sector
        .0
        .checked_mul(SECTOR_SIZE as u64)
        .ok_or(BlockStatus::OutOfRange)?;
    let alignment = config.logical_block_size as u64;
    if !offset.is_multiple_of(alignment) {
        return Err(BlockStatus::Invalid);
    }
    let mut bytes = 0u64;
    for len in lengths {
        if len == 0 || !(len as u64).is_multiple_of(alignment) {
            return Err(BlockStatus::Invalid);
        }
        bytes = bytes
            .checked_add(len as u64)
            .ok_or(BlockStatus::OutOfRange)?;
    }
    if bytes > config.max_request_bytes as u64 {
        return Err(BlockStatus::Invalid);
    }
    let end = offset.checked_add(bytes).ok_or(BlockStatus::OutOfRange)?;
    if end / SECTOR_SIZE as u64 > config.capacity_sectors || end > i64::MAX as u64 {
        return Err(BlockStatus::OutOfRange);
    }
    Ok(offset)
}
impl Backend<BlockProtocol> for BlockBackend {
    fn handle(&self, request: AcceptedRequest<BlockProtocol>) {
        if request.is_cancelled() || self.shared.state.lock().detached {
            request.finish_error(RequestError::Cancelled);
            return;
        }
        let (kind, offset) = match Self::validate(&self.config, request.message()) {
            Ok(value) => value,
            Err(status) => {
                request.finish(BlockReply { status });
                return;
            }
        };
        let (message, completer) = request.into_parts();
        let completion = BlockCompletion {
            shared: Arc::clone(&self.shared),
            kind,
            completer,
        };
        // Prepare before admission: an allocation failure is a completed error,
        // and must not decrement the sequencer's in-flight write count.
        let prepared = match message {
            BlockRequest::Read { buffers, .. } => self.target.read(offset, buffers, completion),
            BlockRequest::Write { buffers, .. } => self.target.write(offset, buffers, completion),
            BlockRequest::Flush => self.target.flush(completion),
        };
        let io = match prepared {
            Ok(io) => io,
            Err((completion, status)) => {
                completion.completer.finish(BlockReply {
                    status: block_status(status),
                });
                return;
            }
        };
        let start = self.shared.state.lock().admit(kind, io);
        if let Some(io) = start {
            io.start(false);
        }
    }
    fn detached(&self, _: Caller) {
        // The framework has cancelled all queues. Already submitted Linux I/O
        // keeps its leases; queued work observes cancellation before accessing
        // storage. No teardown wait and no forced release of live buffers.
        self.shared.state.lock().detached = true;
    }
}
struct BlockCompletion {
    shared: Arc<Shared>,
    kind: Kind,
    completer: Completer<BlockProtocol>,
}
impl Completion for BlockCompletion {
    fn is_cancelled(&self) -> bool {
        self.completer.is_cancelled()
    }
    fn complete(self, status: TargetStatus) {
        let Self {
            shared,
            kind,
            completer,
        } = self;
        // All Linux access and lease drops precede this callback. A failed or
        // cancelled flush ends its barrier, and earlier write errors do not
        // poison subsequent flushes (each write has its own status).
        let budget = {
            let mut state = shared.state.lock();
            state.ended(kind);
            state.waiting.len()
        };
        completer.finish(BlockReply {
            status: block_status(status),
        });
        // Bound IRQ work even if another CPU keeps accepting requests. Every
        // started operation supplies another completion to drain newer entries.
        for _ in 0..budget {
            let next = shared.state.lock().next();
            let Some(io) = next else { break };
            // Completion can be an IRQ: the work record was reserved at handle.
            io.start(true);
        }
    }
}
fn block_status(status: TargetStatus) -> BlockStatus {
    match status {
        TargetStatus::Success => BlockStatus::Success,
        TargetStatus::IoError => BlockStatus::IoError,
        TargetStatus::Invalid => BlockStatus::Invalid,
        TargetStatus::ReadOnly => BlockStatus::ReadOnly,
        TargetStatus::Unsupported => BlockStatus::Unsupported,
        TargetStatus::NoSpace => BlockStatus::NoSpace,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flush_waits_for_all_writes_and_holds_later_work() {
        let mut sequence = Sequence::new().unwrap();
        assert_eq!(sequence.admit(Kind::Write, 1), Some(1));
        assert_eq!(sequence.admit(Kind::Write, 2), Some(2));
        assert_eq!(sequence.admit(Kind::Flush, 3), None);
        assert_eq!(sequence.admit(Kind::Write, 4), None);
        assert_eq!(sequence.admit(Kind::Flush, 5), None);
        sequence.ended(Kind::Write);
        assert_eq!(sequence.next(), None);
        sequence.ended(Kind::Write);
        assert_eq!(sequence.next(), Some(3));
        assert_eq!(sequence.next(), None);
        sequence.ended(Kind::Flush); // Failure/cancellation ends a barrier too.
        assert_eq!(sequence.next(), Some(4));
        assert_eq!(sequence.next(), None);
        sequence.ended(Kind::Write);
        assert_eq!(sequence.next(), Some(5));
        sequence.ended(Kind::Flush);
        assert_eq!(sequence.next(), None);
    }
    #[test]
    fn reads_do_not_delay_a_flush_and_pending_storage_is_bounded() {
        let mut sequence = Sequence::new().unwrap();
        assert_eq!(sequence.admit(Kind::Read, 1), Some(1));
        assert_eq!(sequence.admit(Kind::Flush, 2), Some(2));
        for id in 0..abi::MAX_DEPTH - 2 {
            assert_eq!(sequence.admit(Kind::Read, id + 3), None);
        }
        sequence.ended(Kind::Flush);
        for id in 0..abi::MAX_DEPTH - 2 {
            assert_eq!(sequence.next(), Some(id + 3));
            sequence.ended(Kind::Read);
        }
        sequence.ended(Kind::Read);
        assert_eq!(sequence.next(), None);
    }
    #[test]
    fn checked_ranges_empty_alignment_limits_and_overflow() {
        let config = BlockConfig {
            capacity_sectors: 128,
            logical_block_size: 4096,
            max_segments: 2,
            max_request_bytes: 8192,
            read_only: false,
            flush_supported: true,
        };
        let check = |sector, lengths: &[usize]| {
            validate_range(&config, Sector(sector), lengths.iter().copied())
        };
        assert_eq!(check(0, &[4096, 4096]), Ok(0));
        assert_eq!(check(120, &[4096]), Ok(61440));
        assert_eq!(check(128, &[4096]), Err(BlockStatus::OutOfRange));
        assert_eq!(check(u64::MAX, &[4096]), Err(BlockStatus::OutOfRange));
        for lengths in [&[][..], &[0], &[512], &[4096, 4096, 4096], &[12288]] {
            assert_eq!(check(0, lengths), Err(BlockStatus::Invalid));
        }
        assert_eq!(check(1, &[4096]), Err(BlockStatus::Invalid));
    }
}
