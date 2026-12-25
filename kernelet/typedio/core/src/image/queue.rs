// SPDX-License-Identifier: MPL-2.0
//! Queue slots are retained independently of frontend lifetime.
//! Lock order is registry, then queue state; the registry is never held in a service.
use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    marker::PhantomData,
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use ostd::{
    irq::IrqLine,
    mm::{HasSize, PAGE_SIZE, USegment},
    sync::{LocalIrqDisabled, SpinLock},
};

use super::{CancelError, DiscoverError, OpenError, TransportError, digests, service};
use crate::{Message, Protocol, RequestError, TransferError, abi, wire_bytes, wire_from_bytes};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestTag(pub u64);
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestId {
    queue: u64,
    sequence: u64,
}
pub struct Completion<R> {
    pub id: RequestId,
    pub tag: RequestTag,
    pub result: Result<R, RequestError>,
}
pub struct SubmitError<R> {
    pub request: R,
    pub error: TransferError,
}
impl<R> core::fmt::Debug for SubmitError<R> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SubmitError")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, Copy, Debug)]
pub struct QueueOptions {
    pub depth: u32,
    pub buffer_slots: u32,
    pub max_buffer_pages: u32,
}
impl Default for QueueOptions {
    fn default() -> Self {
        Self {
            depth: 64,
            buffer_slots: 256,
            max_buffer_pages: 256,
        }
    }
}
bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct QueueEvents: u32 {
        const COMPLETION_AVAILABLE = abi::COMPLETION_AVAILABLE;
        const CAPACITY_AVAILABLE = abi::CAPACITY_AVAILABLE;
        const BUFFER_RETURNED = abi::BUFFER_RETURNED;
    }
}

pub struct Device<P: Protocol> {
    attachment: u32,
    config: P::Config,
}
/// Discovers and validates every attachment of the requested protocol.
pub fn discover<P: Protocol>() -> Result<Vec<Device<P>>, DiscoverError> {
    const {
        assert!(size_of::<<P::Config as Message>::Wire>() <= abi::MAX_WIRE_SIZE);
    }
    let mut devices = Vec::new();
    for index in 0..abi::MAX_ATTACHMENTS {
        let mut info = abi::DeviceInfo::default();
        match service(
            abi::DISCOVER,
            [P::ID, index as u64, &mut info as *mut _ as u64, 0],
        ) {
            Err(TransportError(abi::ENOENT)) => return Ok(devices),
            Err(error) => return Err(error),
            Ok(_) => (),
        }
        if info.abi_version != abi::VERSION
            || info.digests != digests::<P>()
            || info.reserved != 0
            || info.config_len as usize != size_of::<<P::Config as Message>::Wire>()
        {
            return Err(TransportError(abi::EINVAL));
        }
        let mut wire = crate::zero_wire::<P::Config>();
        service(
            abi::GET_CONFIG,
            [
                info.attachment as u64,
                &mut wire as *mut _ as u64,
                info.config_len as u64,
                0,
            ],
        )?;
        let config = P::Config::decode(&wire, &mut DecodeCx::default())
            .map_err(|e| TransportError(e.errno()))?;
        devices
            .try_reserve(1)
            .map_err(|_| TransportError(abi::ENOMEM))?;
        devices.push(Device {
            attachment: info.attachment,
            config,
        });
    }
    Ok(devices)
}
impl<P: Protocol> Device<P> {
    pub fn config(&self) -> &P::Config {
        &self.config
    }
    /// Opens a queue. Requires task context, enabled IRQs, and no spin locks.
    pub fn open_queue(&self, options: QueueOptions) -> Result<Queue<P>, OpenError> {
        const {
            assert!(size_of::<<P::Request as Message>::Wire>() <= abi::MAX_WIRE_SIZE);
            assert!(size_of::<<P::Reply as Message>::Wire>() <= abi::MAX_WIRE_SIZE);
        }
        if options.depth == 0
            || options.depth > abi::MAX_DEPTH
            || options.buffer_slots > abi::MAX_BUFFER_SLOTS
            || options.max_buffer_pages == 0
            || options.max_buffer_pages > abi::MAX_BUFFER_PAGES
        {
            return Err(TransportError(abi::EINVAL));
        }
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(options.buffer_slots as usize)
            .map_err(|_| TransportError(abi::ENOMEM))?;
        slots.resize_with(options.buffer_slots as usize, || None);
        let mut saved = VecDeque::new();
        saved
            .try_reserve_exact(options.depth as usize)
            .map_err(|_| TransportError(abi::ENOMEM))?;
        let mut tags = Vec::new();
        tags.try_reserve_exact(options.depth as usize)
            .map_err(|_| TransportError(abi::ENOMEM))?;
        tags.resize(options.depth as usize, None);
        let cleanup_line = IrqLine::alloc().map_err(|_| TransportError(abi::ENOSPC))?;
        let inner = Arc::try_new(Inner {
            id: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            next: AtomicU64::new(1),
            options,
            state: SpinLock::new(State {
                slots,
                saved,
                spare: Some(new_pop_out()),
                tags,
                binding: None,
                events: 0,
                armed: false,
                blocked: false,
            }),
            cleanup_line,
            discard_reply: discard_reply::<P>,
        })
        .map_err(|_| TransportError(abi::ENOMEM))?;
        // Reserve registry space before creating the host queue. Its entry retains
        // the slot table from open through RETIRE, with no allocation in Drop.
        let registry_index = {
            let mut registry = REGISTRY.lock();
            let index = registry
                .iter()
                .position(Option::is_none)
                .ok_or(TransportError(abi::ENOSPC))?;
            registry[index] = Some(inner.clone());
            index
        };
        ostd::irq::register_transport_cleanup(cleanup_closed);
        let wire = abi::QueueOptions {
            depth: options.depth,
            buffer_slots: options.buffer_slots,
            max_buffer_pages: options.max_buffer_pages,
            reserved: 0,
            digests: digests::<P>(),
        };
        let id = match service(
            abi::OPEN_QUEUE,
            [self.attachment as u64, &wire as *const _ as u64, 0, 0],
        ) {
            Ok(id) => id,
            Err(error) => {
                REGISTRY.lock()[registry_index] = None;
                return Err(error);
            }
        };
        inner.id.store(id, Ordering::Release);
        Ok(Queue {
            inner,
            protocol: PhantomData,
        })
    }
}

struct Slot {
    transaction: u64,
    _segment: USegment,
}
struct State {
    slots: Vec<Option<Slot>>,
    // Raw saved results keep cancellation independent of protocol reply types.
    saved: VecDeque<Box<abi::PopOut>>,
    // A pop record is larger than a page, and completions are popped from
    // interrupt callbacks and deep call chains. Keep it off the stack and
    // reuse one allocation.
    spare: Option<Box<abi::PopOut>>,
    tags: Vec<Option<RequestTag>>,
    binding: Option<IrqLine>,
    events: u32,
    armed: bool,
    blocked: bool,
}
impl State {
    fn publish(&mut self, events: u32) {
        self.events |= events;
        if self.armed {
            self.armed = false;
            if let Some(line) = &self.binding {
                line.raise();
            }
        }
    }
    fn capacity(&mut self) {
        if self.blocked {
            self.blocked = false;
            self.publish(abi::CAPACITY_AVAILABLE);
        }
    }
}
struct Inner {
    id: AtomicU64,
    closed: AtomicBool,
    next: AtomicU64,
    options: QueueOptions,
    state: SpinLock<State, LocalIrqDisabled>,
    cleanup_line: IrqLine,
    discard_reply: fn(&abi::PopOut),
}
static REGISTRY: SpinLock<[Option<Arc<Inner>>; abi::MAX_QUEUES], LocalIrqDisabled> =
    SpinLock::new([const { None }; abi::MAX_QUEUES]);

/// A concrete encoding transaction. Dropping an uncommitted transaction rolls back.
#[derive(Default)]
pub struct EncodeCx<'a> {
    queue: Option<&'a Inner>,
    transaction: u64,
    count: usize,
    credit: Option<usize>,
    dry_run: bool,
    committed: bool,
}
impl EncodeCx<'_> {
    pub(super) fn reserve(&mut self, segment: &USegment) -> Result<u32, TransferError> {
        let queue = self.queue.ok_or(TransferError::Unsupported)?;
        self.count += 1;
        if self.count > queue.options.buffer_slots as usize
            || segment.size() / PAGE_SIZE > queue.options.max_buffer_pages as usize
        {
            return Err(TransferError::Invalid);
        }
        if self.dry_run {
            return Ok(0);
        }
        let mut state = queue.state.lock();
        let Some(index) = state.slots.iter().position(Option::is_none) else {
            state.blocked = true;
            return Err(TransferError::WouldBlock);
        };
        state.slots[index] = Some(Slot {
            transaction: self.transaction,
            _segment: segment.clone(),
        });
        Ok(index as u32)
    }
    pub fn rollback(&mut self) {
        if self.committed || self.dry_run {
            return;
        }
        if let Some(queue) = self.queue {
            for index in 0..queue.options.buffer_slots as usize {
                let removed = {
                    let mut state = queue.state.lock();
                    if state.slots[index]
                        .as_ref()
                        .is_some_and(|s| s.transaction == self.transaction)
                    {
                        let slot = state.slots[index].take();
                        state.capacity();
                        slot
                    } else {
                        None
                    }
                };
                drop(removed);
            }
            if let Some(index) = self.credit.take() {
                let mut state = queue.state.lock();
                state.tags[index] = None;
                state.capacity();
            }
        }
        self.committed = true;
    }
}
impl Drop for EncodeCx<'_> {
    fn drop(&mut self) {
        self.rollback();
    }
}
#[derive(Default)]
pub struct DecodeCx<'a> {
    pub(super) discard: bool,
    lifetime: PhantomData<&'a ()>,
}

/// An image queue. Submission may sleep in the host; other methods are IRQ-safe.
pub struct Queue<P: Protocol> {
    inner: Arc<Inner>,
    protocol: PhantomData<fn() -> P>,
}
impl<P: Protocol> Queue<P> {
    pub fn try_submit(
        &self,
        request: P::Request,
        tag: RequestTag,
    ) -> Result<RequestId, SubmitError<P::Request>> {
        let result = self.submit(&request, tag);
        result.map_err(|error| SubmitError { request, error })
    }
    fn submit(&self, request: &P::Request, tag: RequestTag) -> Result<RequestId, TransferError> {
        let inner = &self.inner;
        // Preflight distinguishes requests exceeding total slots from temporary pressure.
        request.encode(&mut EncodeCx {
            queue: Some(inner),
            dry_run: true,
            ..Default::default()
        })?;
        let transaction = inner
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| TransferError::Invalid)?;
        let credit = {
            let mut state = inner.state.lock();
            // Cancellation can move a completion into the image backlog. Its tag
            // must stay reserved even though the host has freed that request record.
            if state.tags.contains(&Some(tag)) {
                return Err(TransferError::Invalid);
            }
            let Some(index) = state.tags.iter().position(Option::is_none) else {
                state.blocked = true;
                return Err(TransferError::WouldBlock);
            };
            state.tags[index] = Some(tag);
            index
        };
        let mut cx = EncodeCx {
            queue: Some(inner),
            transaction,
            credit: Some(credit),
            ..Default::default()
        };
        let wire = request.encode(&mut cx)?;
        let id = inner.id.load(Ordering::Acquire);
        let result = service(
            abi::SUBMIT,
            [
                id,
                wire_bytes::<P::Request>(&wire).as_ptr() as u64,
                size_of::<<P::Request as Message>::Wire>() as u64,
                tag.0,
            ],
        );
        match result {
            Ok(sequence) => {
                cx.committed = true;
                Ok(RequestId {
                    queue: id,
                    sequence,
                })
            }
            Err(error) => Err(match error.0 {
                abi::EAGAIN => TransferError::WouldBlock,
                abi::ENOMEM => TransferError::NoMemory,
                abi::EOPNOTSUPP => TransferError::Unsupported,
                _ => TransferError::Invalid,
            }),
        }
    }
    /// Drains one result and a bounded return batch. An ABI failure is fatal,
    /// never silently reported as an empty queue.
    pub fn try_pop_completion(&self) -> Option<Completion<P::Reply>> {
        let (out, returned) = {
            let mut state = self.inner.state.lock();
            let (out, returned) = if let Some(saved) = state.saved.pop_front() {
                (Some(saved), [const { None }; abi::RETURN_BATCH])
            } else {
                self.inner.pop(&mut state)
            };
            if let Some(out) = &out {
                let index = state
                    .tags
                    .iter()
                    .position(|tag| *tag == Some(RequestTag(out.tag)))
                    .expect("TypedIO completion has no reserved tag");
                state.tags[index] = None;
                state.capacity();
            }
            (out, returned)
        };
        drop(returned);
        out.map(|out| {
            let completion = Completion {
                id: RequestId {
                    queue: self.inner.id.load(Ordering::Acquire),
                    sequence: out.request,
                },
                tag: RequestTag(out.tag),
                result: decode_reply::<P>(&out),
            };
            self.inner.recycle(out);
            completion
        })
    }
    pub fn cancel(&self, id: RequestId) -> Result<(), CancelError> {
        if id.queue != self.inner.id.load(Ordering::Acquire) {
            return Err(TransportError(abi::EINVAL));
        }
        let result = service(abi::CANCEL, [id.queue, id.sequence, 0, 0]).map(|_| ());
        // ENOENT also means a completed request whose record still needs POP.
        // Drain regardless of CANCEL's result and preserve the completion below.
        let returned = {
            let mut state = self.inner.state.lock();
            let (out, returned) = self.inner.pop(&mut state);
            if let Some(out) = out {
                state.saved.push_back(out);
                state.publish(abi::COMPLETION_AVAILABLE);
            }
            returned
        };
        drop(returned);
        result
    }
    pub fn bind_irq(&self, line: &IrqLine) -> Result<(), TransportError> {
        let mut state = self.inner.state.lock();
        service(
            abi::BIND_IRQ,
            [
                self.inner.id.load(Ordering::Acquire),
                line.num() as u64,
                0,
                0,
            ],
        )?;
        state.armed = false;
        let old = state.binding.replace(line.clone());
        drop(state);
        drop(old);
        Ok(())
    }
    pub fn take_events(&self) -> QueueEvents {
        let mut state = self.inner.state.lock();
        state.armed = false;
        let flags = service(
            abi::TAKE_EVENTS,
            [self.inner.id.load(Ordering::Acquire), 0, 0, 0],
        )
        .expect("TypedIO TAKE_EVENTS failed");
        QueueEvents::from_bits_retain(flags as u32 | core::mem::take(&mut state.events))
    }
    pub fn rearm_irq(&self) -> bool {
        let mut state = self.inner.state.lock();
        if !state.saved.is_empty() || state.events != 0 {
            return false;
        }
        state.armed = service(abi::REARM, [self.inner.id.load(Ordering::Acquire), 0, 0, 0])
            .expect("TypedIO REARM failed")
            != 0;
        state.armed
    }
    /// Acknowledges coalesced causes and rearms after a bounded drain.
    ///
    /// Returns false if completions or buffer returns still need draining.
    /// The caller must retry blocked submissions after this call: capacity
    /// causes are acknowledged even when records remain. Publication after
    /// successful rearming raises the bound IRQ, including on another vCPU.
    pub fn take_events_and_rearm(&self) -> bool {
        let mut state = self.inner.state.lock();
        state.events = 0;
        state.armed = false;
        if !state.saved.is_empty() {
            return false;
        }
        state.armed = service(abi::REARM, [self.inner.id.load(Ordering::Acquire), 1, 0, 0])
            .expect("TypedIO acknowledge/REARM failed")
            != 0;
        state.armed
    }
}
impl Inner {
    fn pop(
        &self,
        state: &mut State,
    ) -> (Option<Box<abi::PopOut>>, [Option<Slot>; abi::RETURN_BATCH]) {
        let mut out = state.spare.take().unwrap_or_else(new_pop_out);
        let present = service(
            abi::POP,
            [
                self.id.load(Ordering::Acquire),
                &mut *out as *mut abi::PopOut as u64,
                1,
                0,
            ],
        )
        .expect("TypedIO POP failed");
        assert!(
            present <= 1
                && out.return_count as usize <= abi::RETURN_BATCH
                && out.reply_len as usize <= abi::MAX_WIRE_SIZE,
            "invalid TypedIO POP header"
        );
        let mut returned = [const { None }; abi::RETURN_BATCH];
        for (at, slot) in out.returns[..out.return_count as usize].iter().enumerate() {
            returned[at] = Some(
                state
                    .slots
                    .get_mut(*slot as usize)
                    .expect("invalid TypedIO slot")
                    .take()
                    .expect("duplicate TypedIO return"),
            );
        }
        if out.return_count != 0 {
            state.capacity();
        }
        if present == 1 {
            (Some(out), returned)
        } else {
            state.spare = Some(out);
            (None, returned)
        }
    }
    /// Keeps a decoded pop record for the next pop.
    fn recycle(&self, out: Box<abi::PopOut>) {
        let spare = self.state.lock().spare.replace(out);
        drop(spare);
    }
}
/// Allocates a pop record. The host overwrites the header and the live reply
/// bytes of each pop, so a reused record needs no clearing.
#[inline(never)]
fn new_pop_out() -> Box<abi::PopOut> {
    Box::new(abi::PopOut::default())
}
impl<P: Protocol> Drop for Queue<P> {
    fn drop(&mut self) {
        let id = self.inner.id.load(Ordering::Acquire);
        service(abi::CLOSE_QUEUE, [id, 0, 0, 0]).expect("TypedIO CLOSE failed");
        service(
            abi::BIND_IRQ,
            [id, self.inner.cleanup_line.num() as u64, 0, 0],
        )
        .expect("TypedIO cleanup binding failed");
        let old = self.inner.state.lock().binding.take();
        drop(old);
        self.inner.closed.store(true, Ordering::Release);
        // The next timer tick continues draining even if REARM reports pending work.
        let _ = service(abi::REARM, [id, 0, 0, 0]);
    }
}

fn decode_reply<P: Protocol>(out: &abi::PopOut) -> Result<P::Reply, RequestError> {
    decode_reply_with::<P>(out, &mut DecodeCx::default())
}
fn decode_reply_with<P: Protocol>(
    out: &abi::PopOut,
    cx: &mut DecodeCx<'_>,
) -> Result<P::Reply, RequestError> {
    match out.error {
        0 => wire_from_bytes::<P::Reply>(&out.reply[..out.reply_len as usize])
            .and_then(|wire| P::Reply::decode(&wire, cx))
            .map_err(|_| RequestError::Transfer),
        1 => Err(RequestError::Cancelled),
        2 => Err(RequestError::BackendDropped),
        _ => Err(RequestError::Transfer),
    }
}

fn discard_reply<P: Protocol>(out: &abi::PopOut) {
    // Decode and drop resource fields even when no frontend will observe the result.
    drop(decode_reply_with::<P>(
        out,
        &mut DecodeCx {
            discard: true,
            ..Default::default()
        },
    ));
}

fn cleanup_closed() {
    // At most one batch per queue per interrupt. Timer ticks provide continuation
    // when the budget expires, including returns that arrived before rebinding.
    for index in 0..abi::MAX_QUEUES {
        let inner = {
            REGISTRY.lock()[index]
                .as_ref()
                .filter(|q| q.closed.load(Ordering::Acquire))
                .cloned()
        };
        let Some(inner) = inner else {
            continue;
        };
        let Some(mut state) = inner.state.try_lock() else {
            continue;
        };
        if !inner.closed.load(Ordering::Acquire) {
            continue;
        }
        let id = inner.id.load(Ordering::Acquire);
        service(abi::TAKE_EVENTS, [id, 0, 0, 0]).expect("TypedIO closed TAKE_EVENTS failed");
        let (completion, returned) = if let Some(saved) = state.saved.pop_front() {
            (Some(saved), [const { None }; abi::RETURN_BATCH])
        } else {
            inner.pop(&mut state)
        };
        let retired = state.saved.is_empty()
            && match service(abi::RETIRE_QUEUE, [id, 0, 0, 0]) {
                Ok(_) => true,
                Err(TransportError(abi::EBUSY)) => false,
                Err(error) => panic!("TypedIO RETIRE failed: {:?}", error),
            };
        if !retired {
            service(abi::REARM, [id, 0, 0, 0]).expect("TypedIO closed REARM failed");
        }
        if retired {
            inner.closed.store(false, Ordering::Release);
        }
        drop(state);
        drop(returned);
        if let Some(out) = completion {
            (inner.discard_reply)(&out);
            inner.recycle(out);
        }
        if retired {
            // Serialize registry retirement across vCPUs before another cleanup pass.
            let removed = REGISTRY.lock()[index].take();
            drop(removed);
        }
    }
}
