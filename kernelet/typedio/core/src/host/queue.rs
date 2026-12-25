// SPDX-License-Identifier: MPL-2.0
//! Preallocated request credits, completion/return rings, and IRQ handshake.
use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    mem::size_of,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{
    SpinLock,
    buffer::{Slot, SlotState},
    registry::{Attachment, Caller, Instance},
};
use crate::{Message, Protocol, RequestError, TransferError, abi::*, wire_bytes, wire_from_bytes};

pub struct EncodeCx<'a> {
    destination: Option<&'a Arc<Instance>>,
    endpoints: [u64; MAX_REPLY_ENDPOINTS],
    count: usize,
}
impl Default for EncodeCx<'_> {
    fn default() -> Self {
        Self {
            destination: None,
            endpoints: [0; MAX_REPLY_ENDPOINTS],
            count: 0,
        }
    }
}
impl EncodeCx<'_> {
    pub fn rollback(&mut self) {
        if let Some(instance) = self.destination {
            for id in &self.endpoints[..self.count] {
                instance.remove_endpoint(*id, true);
            }
        }
        self.count = 0;
    }
    pub(super) fn endpoint(
        &mut self,
        endpoint: Arc<super::pipe::Endpoint>,
    ) -> Result<u64, TransferError> {
        let destination = self.destination.ok_or(TransferError::Unsupported)?;
        if self.count == MAX_REPLY_ENDPOINTS {
            endpoint.abort_delivery();
            return Err(TransferError::WouldBlock);
        }
        let id = destination
            .register_endpoint(endpoint.clone())
            .inspect_err(|_| endpoint.abort_delivery())?;
        self.endpoints[self.count] = id;
        self.count += 1;
        Ok(id)
    }
    fn commit(&mut self) {
        self.count = 0;
    }
}
impl Drop for EncodeCx<'_> {
    fn drop(&mut self) {
        self.rollback();
    }
}
/// Constructed only by transport admission, never by a backend.
pub struct DecodeCx<'a> {
    pub(super) queue: &'a Arc<Queue>,
}

pub(super) struct Record {
    pub sequence: u64,
    pub tag: u64,
    pub occupied: bool,
    pub done: bool,
    pub cancelled: bool,
    pub error: u32,
    pub len: usize,
    pub reply: [u8; MAX_WIRE_SIZE],
    pub endpoints: [u64; MAX_REPLY_ENDPOINTS],
    pub endpoint_count: usize,
}
pub(super) struct State {
    pub closed: bool,
    pub next: u64,
    pub records: Vec<Record>,
    pub slots: Vec<SlotState>,
    pub completions: VecDeque<usize>,
    pub returns: VecDeque<u32>,
    pub events: u32,
    pub armed: bool,
    pub line: Option<u32>,
    pub vcpu: u32,
    pub blocked: bool,
    pub dispatch_blocked: bool,
    pub pop: Box<PopOut>,
}
impl State {
    pub fn publish(&mut self, queue: &Queue, events: u32) {
        self.events |= events;
        if self.armed {
            self.armed = false;
            if let Some(line) = self.line {
                queue.instance.notify(self.vcpu, line);
            }
        }
    }
    pub fn capacity(&mut self, queue: &Queue) {
        if self.blocked {
            self.blocked = false;
            self.publish(queue, CAPACITY_AVAILABLE);
        }
    }
}
pub(super) struct Queue {
    pub instance: Arc<Instance>,
    pub attachment: Arc<Attachment>,
    pub caller: Caller,
    pub state: SpinLock<State>,
    pub slots: Vec<Slot>,
    pub max_pages: u32,
    // A submission gate preserves inline handler order. Contenders get EAGAIN;
    // it is never waited upon and no Linux lock is held while calling a backend.
    submitting: AtomicBool,
    snapshot: UnsafeCell<Vec<u8>>,
}
// SAFETY: State is locked; snapshot is accessed only while owning the submission gate.
unsafe impl Send for Queue {}
// SAFETY: Slot bytes use opaque C copies and slot lifetimes are independently retained.
unsafe impl Sync for Queue {}

pub(super) fn reserve_vec<T>(n: usize) -> Result<Vec<T>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| ENOMEM)?;
    Ok(v)
}
impl Queue {
    pub fn new(
        instance: Arc<Instance>,
        attachment: Arc<Attachment>,
        options: QueueOptions,
    ) -> Result<Arc<Self>, i32> {
        if options.reserved != 0
            || options.depth == 0
            || options.depth > MAX_DEPTH
            || options.buffer_slots > MAX_BUFFER_SLOTS
            || options.max_buffer_pages == 0
            || options.max_buffer_pages > MAX_BUFFER_PAGES
            || options.digests != attachment.digests
        {
            return Err(EINVAL);
        }
        let depth = options.depth as usize;
        let nr_slots = options.buffer_slots as usize;
        let mut records: Vec<Record> = reserve_vec(depth)?;
        // SAFETY: All-zero is a valid, unoccupied Record. The reserved allocation
        // has depth entries; initializing in place avoids a 4 KiB kernel stack copy.
        unsafe {
            core::ptr::write_bytes(records.as_mut_ptr(), 0, depth);
            records.set_len(depth);
        }
        let mut snapshot = reserve_vec(MAX_WIRE_SIZE)?;
        snapshot.resize(MAX_WIRE_SIZE, 0);
        let mut pop = Box::<PopOut>::try_new_uninit().map_err(|_| ENOMEM)?;
        // SAFETY: PopOut contains only integers/byte arrays, all valid when zeroed.
        let pop = unsafe {
            pop.as_mut_ptr().write_bytes(0, 1);
            pop.assume_init()
        };
        let mut slots = reserve_vec(nr_slots)?;
        let mut states = reserve_vec(nr_slots)?;
        for i in 0..nr_slots {
            slots.push(Slot::new(i as u32, options.max_buffer_pages)?);
            states.push(SlotState::Free);
        }
        let mut completions = VecDeque::new();
        completions.try_reserve_exact(depth).map_err(|_| ENOMEM)?;
        let mut returns = VecDeque::new();
        returns.try_reserve_exact(nr_slots).map_err(|_| ENOMEM)?;
        let caller = Caller {
            instance: instance.id(),
            attachment: attachment.id,
        };
        Arc::try_new(Self {
            instance,
            attachment,
            caller,
            slots,
            max_pages: options.max_buffer_pages,
            submitting: AtomicBool::new(false),
            snapshot: UnsafeCell::new(snapshot),
            state: SpinLock::new(State {
                closed: false,
                next: 1,
                records,
                slots: states,
                completions,
                returns,
                events: 0,
                armed: false,
                line: None,
                vcpu: 0,
                blocked: false,
                dispatch_blocked: false,
                pop,
            })
            .map_err(TransferError::errno)?,
        })
        .map_err(|_| ENOMEM)
    }
    pub fn submit(self: &Arc<Self>, ptr: u64, len: u64, tag: u64) -> Result<i64, i32> {
        if len != self.attachment.request_len as u64 {
            return Err(EINVAL);
        }
        if self
            .submitting
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            let mut state = self.state.lock();
            state.dispatch_blocked = true;
            // A release just before setting blocked must not strand the retry.
            if !self.submitting.load(Ordering::Acquire) {
                state.dispatch_blocked = false;
                state.publish(self, CAPACITY_AVAILABLE);
            }
            return Err(EAGAIN);
        }
        struct Gate<'a>(&'a Queue);
        impl Drop for Gate<'_> {
            fn drop(&mut self) {
                let mut state = self.0.state.lock();
                self.0.submitting.store(false, Ordering::Release);
                if state.dispatch_blocked {
                    state.dispatch_blocked = false;
                    state.publish(self.0, CAPACITY_AVAILABLE);
                }
            }
        }
        let _gate = Gate(self);
        let (index, sequence) = {
            let mut state = self.state.lock();
            if state.closed {
                return Err(ESHUTDOWN);
            }
            if state.next > i64::MAX as u64 {
                return Err(EOVERFLOW);
            }
            if state.records.iter().any(|r| r.occupied && r.tag == tag) {
                return Err(EINVAL);
            }
            let Some(index) = state.records.iter().position(|r| !r.occupied) else {
                state.blocked = true;
                return Err(EAGAIN);
            };
            let sequence = state.next;
            let r = &mut state.records[index];
            r.sequence = sequence;
            r.tag = tag;
            r.occupied = true;
            r.done = false;
            r.cancelled = false;
            (index, sequence)
        };
        // SAFETY: This service exclusively owns the gate, and the length was matched
        // against a protocol whose compile-time wire size is bounded.
        let bytes = unsafe { &mut *self.snapshot.get() };
        let result = self
            .instance
            .copy_from(&mut bytes[..len as usize], ptr)
            .and_then(|()| {
                self.attachment
                    .dispatch(self, index, &bytes[..len as usize])
            });
        if let Err(error) = result {
            let mut state = self.state.lock();
            state.records[index].occupied = false;
            if error == EAGAIN {
                state.blocked = true;
            }
            return Err(error);
        }
        Ok(sequence as i64)
    }
    /// Makes all provisional leases visible atomically before invoking the backend.
    pub fn accept(&self) -> Result<(), i32> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(ESHUTDOWN);
        }
        for slot in &mut state.slots {
            if *slot == SlotState::Provisional {
                *slot = SlotState::Leased;
            }
        }
        state.next += 1;
        Ok(())
    }
    pub fn finish<P: Protocol>(&self, index: usize, reply: Result<P::Reply, RequestError>) {
        let mut cx = EncodeCx {
            destination: Some(&self.instance),
            ..EncodeCx::default()
        };
        let wire = match &reply {
            Ok(r) => r.encode(&mut cx).map_err(|_| RequestError::Transfer),
            Err(e) => Err(*e),
        };
        let mut state = self.state.lock();
        let closed = state.closed;
        let r = &mut state.records[index];
        let result = if closed || r.cancelled {
            Err(RequestError::Cancelled)
        } else {
            wire
        };
        match result {
            Ok(w) => {
                r.endpoints[..cx.count].copy_from_slice(&cx.endpoints[..cx.count]);
                r.endpoint_count = cx.count;
                cx.commit();
                let bytes = wire_bytes::<P::Reply>(&w);
                r.reply[..bytes.len()].copy_from_slice(bytes);
                r.len = bytes.len();
                r.error = 0;
            }
            Err(e) => {
                r.error = e as u32;
                r.len = 0;
            }
        }
        r.done = true;
        state.completions.push_back(index);
        state.publish(self, COMPLETION_AVAILABLE);
        drop(state);
        // Roll back before dropping the original endpoints, outside the queue lock.
        drop(cx);
        drop(reply);
    }
    pub fn close(&self) {
        let mut state = self.state.lock();
        state.closed = true;
        for r in &mut state.records {
            if r.occupied {
                r.cancelled = true;
                // Unread endpoint-bearing completions still belong to the queue.
                // POP transfers ownership only after its successful output copy.
                if r.endpoint_count != 0 {
                    for id in &r.endpoints[..r.endpoint_count] {
                        self.instance.remove_endpoint(*id, false);
                    }
                    r.endpoint_count = 0;
                    r.error = RequestError::Cancelled as u32;
                    r.len = 0;
                }
            }
        }
        drop(state);
        self.attachment.cancelled();
    }
    pub fn retired(&self) -> bool {
        let s = self.state.lock();
        s.closed
            && !s.records.iter().any(|r| r.occupied)
            && s.slots.iter().all(|s| *s == SlotState::Free)
    }
    pub fn pop(&self, ptr: u64, prefix: bool) -> Result<i64, i32> {
        let mut s = self.state.lock();
        // Prefix callers never observe the unused reply tail. Keep the header
        // initialized without clearing 4 KiB for each eight-byte block reply.
        s.pop.request = 0;
        s.pop.tag = 0;
        s.pop.error = 0;
        s.pop.reply_len = 0;
        s.pop.returns.fill(0);
        let completion = s.completions.front().copied();
        if let Some(index) = completion {
            let State { records, pop, .. } = &mut *s;
            let r = &records[index];
            pop.request = r.sequence;
            pop.tag = r.tag;
            pop.error = r.error;
            pop.reply_len = r.len as u32;
            pop.reply[..r.len].copy_from_slice(&r.reply[..r.len]);
        }
        let n = s.returns.len().min(RETURN_BATCH);
        for i in 0..n {
            s.pop.returns[i] = s.returns[i];
        }
        s.pop.return_count = n as u32;
        s.pop.more_returns = (s.returns.len() > n) as u32;
        // No record is consumed on a failed/partial copy. The caller must ignore
        // PopOut on EFAULT. Concurrent drains serialize with this bounded copy.
        if prefix {
            let len = core::mem::offset_of!(PopOut, reply) + s.pop.reply_len as usize;
            self.instance.copy_to_record_prefix(ptr, &*s.pop, len)?;
        } else {
            let len = s.pop.reply_len as usize;
            s.pop.reply[len..].fill(0);
            self.instance.copy_to_record(ptr, &*s.pop)?;
        }
        for _ in 0..n {
            let slot = s.returns.pop_front().unwrap();
            s.slots[slot as usize] = SlotState::Free;
        }
        if let Some(index) = completion {
            s.completions.pop_front();
            let r = &s.records[index];
            self.instance
                .publish_endpoints(&r.endpoints[..r.endpoint_count]);
            s.records[index].occupied = false;
            s.records[index].endpoint_count = 0;
        }
        if n != 0 || completion.is_some() {
            s.capacity(self);
        }
        Ok(completion.is_some() as i64)
    }
    pub fn cancel(&self, sequence: u64) -> Result<i64, i32> {
        let mut s = self.state.lock();
        let r = s
            .records
            .iter_mut()
            .find(|r| r.occupied && !r.done && r.sequence == sequence)
            .ok_or(ENOENT)?;
        r.cancelled = true;
        drop(s);
        self.attachment.cancelled();
        Ok(0)
    }
    pub fn bind(&self, line: u64, vcpu: u32) -> Result<i64, i32> {
        if line != UNBOUND && line >= 256 {
            return Err(EINVAL);
        }
        let mut s = self.state.lock();
        s.armed = false;
        s.vcpu = vcpu;
        s.line = if line == UNBOUND {
            None
        } else {
            Some(line as u32)
        };
        Ok(0)
    }
    pub fn take_events(&self) -> i64 {
        let mut s = self.state.lock();
        s.armed = false;
        core::mem::take(&mut s.events) as i64
    }
    pub fn rearm(&self, vcpu: u32, acknowledge: bool) -> i64 {
        let mut s = self.state.lock();
        s.vcpu = vcpu;
        if acknowledge {
            s.events = 0;
        }
        s.armed =
            s.events == 0 && s.completions.is_empty() && s.returns.is_empty() && s.line.is_some();
        s.armed as i64
    }
}

/// Owns the message before its completer, so abandonment returns buffers first.
pub struct AcceptedRequest<P: Protocol> {
    message: P::Request,
    completer: Completer<P>,
}
impl<P: Protocol> AcceptedRequest<P> {
    pub(super) fn new(message: P::Request, queue: Arc<Queue>, index: usize) -> Self {
        Self {
            message,
            completer: Completer {
                queue,
                index,
                finished: false,
                protocol: PhantomData,
            },
        }
    }
    pub fn caller(&self) -> Caller {
        self.completer.caller()
    }
    pub fn message(&self) -> &P::Request {
        &self.message
    }
    pub fn is_cancelled(&self) -> bool {
        self.completer.is_cancelled()
    }
    pub fn into_parts(self) -> (P::Request, Completer<P>) {
        (self.message, self.completer)
    }
    pub fn finish(self, reply: P::Reply) {
        let (message, completer) = self.into_parts();
        drop(message);
        completer.finish(reply);
    }
    pub fn finish_error(self, error: RequestError) {
        let (message, completer) = self.into_parts();
        drop(message);
        completer.finish_error(error);
    }
}
/// A unique completion credit. Finishing and dropping are bounded and IRQ-safe.
pub struct Completer<P: Protocol> {
    queue: Arc<Queue>,
    index: usize,
    finished: bool,
    protocol: PhantomData<fn() -> P>,
}
impl<P: Protocol> Completer<P> {
    pub fn caller(&self) -> Caller {
        self.queue.caller
    }
    pub fn is_cancelled(&self) -> bool {
        self.queue.state.lock().records[self.index].cancelled
    }
    pub fn finish(mut self, reply: P::Reply) {
        self.queue.finish::<P>(self.index, Ok(reply));
        self.finished = true;
    }
    pub fn finish_error(mut self, error: RequestError) {
        self.queue.finish::<P>(self.index, Err(error));
        self.finished = true;
    }
}
impl<P: Protocol> Drop for Completer<P> {
    fn drop(&mut self) {
        if !self.finished {
            self.queue
                .finish::<P>(self.index, Err(RequestError::BackendDropped));
        }
    }
}

pub(super) fn decode<P: Protocol>(queue: &Arc<Queue>, bytes: &[u8]) -> Result<P::Request, i32> {
    if size_of::<<P::Reply as Message>::Wire>() > MAX_WIRE_SIZE {
        return Err(EINVAL);
    }
    let w = wire_from_bytes::<P::Request>(bytes).map_err(TransferError::errno)?;
    P::Request::decode(&w, &mut DecodeCx { queue }).map_err(TransferError::errno)
}
