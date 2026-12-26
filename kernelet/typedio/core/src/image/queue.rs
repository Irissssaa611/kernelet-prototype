// SPDX-License-Identifier: MPL-2.0

//! Typed device discovery, submission transactions and retained queue ownership.
//! Queue keeps buffer loans alive until host return, including after frontend close.
//! EncodeCx and the cleanup registry share this private ownership state.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    marker::PhantomData,
    mem::size_of,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use ostd::{
    irq::IrqLine,
    mm::{HasSize, PAGE_SIZE, USegment},
    sync::{LocalIrqDisabled, SpinLock},
};

use super::{CancelError, DiscoverError, OpenError, TransportError, digests, service};
use crate::{Message, Protocol, RequestError, TransferError, abi, wire_bytes, wire_from_bytes};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RequestTag(pub u64);
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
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
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct QueueEvents: u32 {
        const COMPLETION_AVAILABLE = abi::COMPLETION_AVAILABLE;
        const CAPACITY_AVAILABLE   = abi::CAPACITY_AVAILABLE;
        const BUFFER_RETURNED      = abi::BUFFER_RETURNED;
    }
}

#[path = "device.rs"]
mod device;
pub use device::{Device, discover};

struct Slot {
    previous: Option<usize>,
    _segment: USegment,
}

struct State {
    slots: Vec<Option<Slot>>,
    free_slots: Vec<usize>,
    reserved_slots: usize,
    // Raw backlog results keep cancellation independent of protocol reply types.
    backlog: VecDeque<Box<abi::PopOut>>,
    // A pop record is larger than a page, and completions are popped from
    // interrupt callbacks and deep call chains. Keep it off the stack and
    // recycle records allocated at open; never allocate while popping.
    free_records: Vec<Box<abi::PopOut>>,
    tags: super::tags::Tags,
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

    fn notify_capacity_available(&mut self) {
        if self.blocked {
            self.blocked = false;
            self.publish(abi::CAPACITY_AVAILABLE);
        }
    }
}

struct Inner {
    id: AtomicU64,
    closed: AtomicBool,
    options: QueueOptions,
    state: SpinLock<State, LocalIrqDisabled>,
    cleanup_line: IrqLine,
    cleaning: AtomicBool,
    discard_reply_fn: fn(&abi::PopOut),
}

static CLOSED_QUEUES: AtomicUsize = AtomicUsize::new(0);

static REGISTRY: SpinLock<[Option<Arc<Inner>>; abi::MAX_QUEUES], LocalIrqDisabled> =
    SpinLock::new([const { None }; abi::MAX_QUEUES]);

#[path = "context.rs"]
mod context;
pub use context::{DecodeCx, EncodeCx};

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
        let mut preflight = EncodeCx {
            queue: Some(inner),
            dry_run: true,
            ..Default::default()
        };
        request.encode(&mut preflight)?;
        let credit = {
            let mut state = inner.state.lock();
            // Cancellation can move a completion into the image backlog. Its tag
            // must stay reserved even though the host has freed that request record.
            if state.tags.contains(tag.0) {
                return Err(TransferError::Invalid);
            }
            if state.free_slots.len() - state.reserved_slots < preflight.count {
                state.blocked = true;
                return Err(TransferError::WouldBlock);
            }
            if state.tags.len() == inner.options.depth as usize {
                state.blocked = true;
                return Err(TransferError::WouldBlock);
            }
            state.tags.insert(tag.0);
            state.reserved_slots += preflight.count;
            tag
        };
        let mut cx = EncodeCx {
            queue: Some(inner),
            remaining_slots: preflight.count,
            credit: Some(credit),
            ..Default::default()
        };
        let wire = request.encode(&mut cx)?;
        if cx.remaining_slots != 0 {
            return Err(TransferError::Invalid);
        }
        let id = inner.host_id();
        let result = {
            // SAFETY: wire is initialized for its exact size; cx retains lent frames in queue slots until return.
            unsafe {
                service(
                    abi::SUBMIT,
                    [
                        id,
                        wire_bytes::<P::Request>(&wire).as_ptr() as u64,
                        size_of::<<P::Request as Message>::Wire>() as u64,
                        tag.0,
                    ],
                )
            }
        };
        match result {
            Ok(sequence) => {
                cx.is_settled = true;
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
        let backlog = self.inner.state.lock().backlog.pop_front();
        let (out, returned) = if let Some(backlog) = backlog {
            (Some(backlog), [const { None }; abi::RETURN_BATCH])
        } else {
            self.inner.pop()
        };
        if let Some(out) = &out {
            let mut state = self.inner.state.lock();
            state.tags.remove(out.tag);
            state.notify_capacity_available();
        }
        drop(returned);
        out.map(|out| {
            let completion = Completion {
                id: RequestId {
                    queue: self.inner.host_id(),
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
        if id.queue != self.inner.host_id() {
            return Err(TransportError(abi::EINVAL));
        }
        let result = {
            // SAFETY: The operation contains only scalar handles and flags.
            unsafe { service(abi::CANCEL, [id.queue, id.sequence, 0, 0]) }
        }
        .map(|_| ());
        // ENOENT also means a completed request whose record still needs POP.
        // Drain regardless of CANCEL's result and preserve the completion below.
        let (out, returned) = self.inner.pop();
        if let Some(out) = out {
            let mut state = self.inner.state.lock();
            state.backlog.push_back(out);
            state.publish(abi::COMPLETION_AVAILABLE);
        }
        drop(returned);
        result
    }

    pub fn bind_irq(&self, line: &IrqLine) -> Result<(), super::BindError> {
        let mut state = self.inner.state.lock();
        {
            // SAFETY: The operation contains only scalar handles and flags.
            unsafe {
                service(
                    abi::BIND_IRQ,
                    [self.inner.host_id(), line.num() as u64, 0, 0],
                )
            }
        }?;
        state.armed = false;
        let old = state.binding.replace(line.clone());
        drop(state);
        drop(old);
        Ok(())
    }

    pub fn take_events(&self) -> QueueEvents {
        let mut state = self.inner.state.lock();
        state.armed = false;
        let flags = {
            // SAFETY: The operation contains only scalar handles and flags.
            unsafe {
                service(
                    abi::TAKE_EVENTS,
                    [self.inner.host_id(), abi::TAKE_EVENTS_DISARM, 0, 0],
                )
            }
        }
        .expect("TypedIO TAKE_EVENTS failed");
        QueueEvents::from_bits_retain(flags as u32 | core::mem::take(&mut state.events))
    }

    pub fn rearm_irq(&self) -> bool {
        let mut state = self.inner.state.lock();
        if !state.backlog.is_empty() || state.events != 0 {
            return false;
        }
        state.armed = {
            // SAFETY: The operation contains only scalar handles and flags.
            unsafe { service(abi::REARM, [self.inner.host_id(), abi::REARM_CHECK, 0, 0]) }
        }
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
    pub fn acknowledge_and_rearm(&self) -> bool {
        let mut state = self.inner.state.lock();
        state.events = 0;
        state.armed = false;
        if !state.backlog.is_empty() {
            return false;
        }
        state.armed = {
            // SAFETY: The operation contains only scalar handles and flags.
            unsafe {
                service(
                    abi::REARM,
                    [self.inner.host_id(), abi::REARM_ACKNOWLEDGE, 0, 0],
                )
            }
        }
        .expect("TypedIO acknowledge/REARM failed")
            != 0;
        state.armed
    }
}

impl Inner {
    fn try_new(
        options: QueueOptions,
        discard_reply_fn: fn(&abi::PopOut),
    ) -> Result<Arc<Self>, TransportError> {
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(options.buffer_slots as usize)
            .map_err(|_| TransportError(abi::ENOMEM))?;
        slots.resize_with(options.buffer_slots as usize, || None);
        let mut free_slots = Vec::new();
        free_slots
            .try_reserve_exact(options.buffer_slots as usize)
            .map_err(|_| TransportError(abi::ENOMEM))?;
        free_slots.extend(0..options.buffer_slots as usize);
        let mut backlog = VecDeque::new();
        backlog
            .try_reserve_exact(options.depth as usize)
            .map_err(|_| TransportError(abi::ENOMEM))?;
        let tags = super::tags::Tags::try_new(options.depth as usize)
            .map_err(|_| TransportError(abi::ENOMEM))?;
        let cleanup_line = IrqLine::alloc().map_err(|_| TransportError(abi::ENOSPC))?;
        Arc::try_new(Inner {
            id: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            options,
            state: SpinLock::new(State {
                slots,
                free_slots,
                reserved_slots: 0,
                backlog,
                free_records: new_pop_records(options.depth as usize + 1)?,
                tags,
                binding: None,
                events: 0,
                armed: false,
                blocked: false,
            }),
            cleanup_line,
            cleaning: AtomicBool::new(false),
            discard_reply_fn,
        })
        .map_err(|_| TransportError(abi::ENOMEM))
    }

    fn host_id(&self) -> u64 {
        // Pairs with the publication after OPEN_QUEUE succeeds.
        self.id.load(Ordering::Acquire)
    }

    fn pop(&self) -> (Option<Box<abi::PopOut>>, [Option<Slot>; abi::RETURN_BATCH]) {
        let Some(mut out) = self.state.lock().free_records.pop() else {
            return (None, [const { None }; abi::RETURN_BATCH]);
        };
        let present = {
            // SAFETY: out is an exclusive boxed PopOut retained throughout the call.
            unsafe {
                service(
                    abi::POP,
                    [
                        self.host_id(),
                        &mut *out as *mut abi::PopOut as u64,
                        abi::POP_PREFIX,
                        0,
                    ],
                )
            }
        }
        .expect("TypedIO POP failed");
        assert!(
            present <= 1
                && out.return_count as usize <= abi::RETURN_BATCH
                && out.reply_len as usize <= abi::MAX_WIRE_SIZE,
            "invalid TypedIO POP header"
        );
        let mut state = self.state.lock();
        let mut returned = [const { None }; abi::RETURN_BATCH];
        for (position, slot_index) in out.returns[..out.return_count as usize].iter().enumerate() {
            returned[position] = Some(
                state
                    .slots
                    .get_mut(*slot_index as usize)
                    .expect("invalid TypedIO slot")
                    .take()
                    .expect("duplicate TypedIO return"),
            );
        }
        state.free_slots.extend(
            out.returns[..out.return_count as usize]
                .iter()
                .map(|slot| *slot as usize),
        );
        if out.return_count != 0 {
            state.notify_capacity_available();
        }
        if present == 1 {
            (Some(out), returned)
        } else {
            state.free_records.push(out);
            (None, returned)
        }
    }

    /// Keeps a decoded pop record for the next pop.
    fn recycle(&self, out: Box<abi::PopOut>) {
        self.state.lock().free_records.push(out);
    }
}

/// Allocates all POP storage in task context, before opening the host queue.
fn new_pop_records(count: usize) -> Result<Vec<Box<abi::PopOut>>, TransportError> {
    let mut records = Vec::new();
    records
        .try_reserve_exact(count)
        .map_err(|_| TransportError(abi::ENOMEM))?;
    for _ in 0..count {
        records
            .push(Box::try_new(abi::PopOut::default()).map_err(|_| TransportError(abi::ENOMEM))?);
    }
    Ok(records)
}

impl<P: Protocol> Drop for Queue<P> {
    fn drop(&mut self) {
        let id = self.inner.host_id();
        {
            // SAFETY: The operation contains only scalar handles and flags.
            unsafe { service(abi::CLOSE_QUEUE, [id, 0, 0, 0]) }
        }
        .expect("TypedIO CLOSE failed");
        {
            // SAFETY: The operation contains only scalar handles and flags.
            unsafe {
                service(
                    abi::BIND_IRQ,
                    [id, self.inner.cleanup_line.num() as u64, 0, 0],
                )
            }
        }
        .expect("TypedIO cleanup binding failed");
        let old = self.inner.state.lock().binding.take();
        drop(old);
        CLOSED_QUEUES.fetch_add(1, Ordering::Release);
        self.inner.closed.store(true, Ordering::Release);
        // The next timer tick continues draining even if REARM reports pending work.
        let _ = {
            // SAFETY: The operation contains only scalar handles and flags.
            unsafe { service(abi::REARM, [id, abi::REARM_CHECK, 0, 0]) }
        };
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
        code if code == RequestError::Cancelled as u32 => Err(RequestError::Cancelled),
        code if code == RequestError::BackendDropped as u32 => Err(RequestError::BackendDropped),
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

#[path = "cleanup.rs"]
mod cleanup;
use cleanup::cleanup_closed;
