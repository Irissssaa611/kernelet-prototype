// SPDX-License-Identifier: MPL-2.0

//! Preallocated request credits, completion/return rings, and IRQ handshake.

use alloc::{boxed::Box, collections::VecDeque, sync::Arc, vec::Vec};
use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    sync::atomic::{AtomicBool, Ordering},
};

use super::{
    Mutex, SpinLock,
    buffer::{Slot, SlotState},
    registry::{Attachment, Caller, Instance},
    sync::LockClass,
};
use crate::{Message, Protocol, RequestError, TransferError, abi::*, wire_bytes, wire_from_bytes};

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum PopMode {
    Full,
    Prefix,
}

impl TryFrom<u64> for PopMode {
    type Error = i32;
    fn try_from(mode: u64) -> Result<Self, i32> {
        match mode {
            POP_FULL => Ok(Self::Full),
            POP_PREFIX => Ok(Self::Prefix),
            _ => Err(EINVAL),
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum RearmMode {
    Check,
    Acknowledge,
}

impl TryFrom<u64> for RearmMode {
    type Error = i32;
    fn try_from(mode: u64) -> Result<Self, i32> {
        match mode {
            REARM_CHECK => Ok(Self::Check),
            REARM_ACKNOWLEDGE => Ok(Self::Acknowledge),
            _ => Err(EINVAL),
        }
    }
}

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
    fn rollback(&mut self) {
        if let Some(instance) = self.destination {
            for id in &self.endpoints[..self.count] {
                instance.remove_endpoint(*id, super::registry::Removal::Rollback);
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
    free_records: Vec<usize>,
    pub slots: Vec<SlotState>,
    pub provisional: Vec<usize>,
    pub completions: VecDeque<usize>,
    pub returns: VecDeque<u32>,
    pub events: u32,
    pub armed: bool,
    pub line: Option<u32>,
    pub vcpu: u32,
    pub blocked: bool,
    pub dispatch_blocked: bool,
}

impl State {
    pub(super) fn publish(&mut self, queue: &Queue, events: u32) {
        self.events |= events;
        if self.armed {
            self.armed = false;
            if let Some(line) = self.line {
                queue.instance.notify(self.vcpu, line);
            }
        }
    }
    pub(super) fn notify_capacity_available(&mut self, queue: &Queue) {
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
    // A submission gate preserves inline handler order. Contenders get EAGAIN;
    // it is never waited upon and no Linux lock is held while calling a backend.
    submitting: AtomicBool,
    snapshot: UnsafeCell<Vec<u8>>,
    // Serializes POP and CLOSE without disabling interrupts during guest copies.
    pop: Mutex<Box<PopOut>>,
}

// SAFETY: Lease::queue is an owned strong count releasable on any CPU; no
// thread-affine guard or other thread-local value is stored in a queue.
unsafe impl Send for Queue {}
// SAFETY: snapshot is exclusive under the submission gate. Slot::lease is
// mutated under state while Free or by its unique KletBuf during Drop; otherwise
// only that KletBuf reads it. POP storage is protected by its sleeping mutex.
unsafe impl Sync for Queue {}

impl Queue {
    pub(super) fn new(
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
        let mut records: Vec<Record> = super::try_vec_with_capacity(depth)?;
        // SAFETY: All-zero is a valid, unoccupied Record. The reserved allocation
        // has depth entries; initializing in place avoids a 4 KiB kernel stack copy.
        unsafe {
            core::ptr::write_bytes(records.as_mut_ptr(), 0, depth);
            records.set_len(depth);
        }
        let mut free_records = super::try_vec_with_capacity(depth)?;
        free_records.extend((0..depth).rev());
        let mut snapshot = super::try_vec_with_capacity(MAX_WIRE_SIZE)?;
        snapshot.resize(MAX_WIRE_SIZE, 0);
        let mut pop = Box::<PopOut>::try_new_uninit().map_err(|_| ENOMEM)?;
        // SAFETY: PopOut contains only integers/byte arrays, all valid when zeroed.
        let pop = unsafe {
            pop.as_mut_ptr().write_bytes(0, 1);
            pop.assume_init()
        };
        let mut slots = super::try_vec_with_capacity(nr_slots)?;
        let mut states = super::try_vec_with_capacity(nr_slots)?;
        for i in 0..nr_slots {
            slots.push(Slot::new(i as u32, options.max_buffer_pages)?);
            states.push(SlotState::Free);
        }
        let completions = super::try_deque_with_capacity(depth)?;
        let returns = super::try_deque_with_capacity(nr_slots)?;
        let caller = Caller {
            instance: instance.id(),
            attachment: attachment.id,
        };
        Arc::try_new(Self {
            instance,
            attachment,
            caller,
            slots,
            submitting: AtomicBool::new(false),
            snapshot: UnsafeCell::new(snapshot),
            pop: Mutex::new_with_class(pop, LockClass::Pop)?,
            state: SpinLock::new_with_class(
                State {
                    closed: false,
                    next: 1,
                    records,
                    free_records,
                    slots: states,
                    provisional: super::try_vec_with_capacity(nr_slots)?,
                    completions,
                    returns,
                    events: 0,
                    armed: false,
                    line: None,
                    vcpu: 0,
                    blocked: false,
                    dispatch_blocked: false,
                },
                LockClass::Queue,
            )?,
        })
        .map_err(|_| ENOMEM)
    }
    pub(super) fn submit(self: &Arc<Self>, ptr: u64, len: u64, tag: u64) -> Result<i64, i32> {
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
            let Some(index) = state.free_records.pop() else {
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
            state.free_records.push(index);
            state.provisional.clear();
            if error == EAGAIN {
                state.blocked = true;
            }
            return Err(error);
        }
        Ok(sequence as i64)
    }

    /// Makes all provisional leases visible atomically before invoking the backend.
    pub(super) fn accept(&self) -> Result<(), i32> {
        let mut state = self.state.lock();
        if state.closed {
            return Err(ESHUTDOWN);
        }
        while let Some(index) = state.provisional.pop() {
            debug_assert!(state.slots[index] == SlotState::Provisional);
            state.slots[index] = SlotState::Leased;
        }
        state.next += 1;
        Ok(())
    }
    pub(super) fn finish<P: Protocol>(&self, index: usize, reply: Result<P::Reply, RequestError>) {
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
    pub(super) fn close(&self) {
        let pop_guard = self.pop.lock();
        let count = {
            let mut state = self.state.lock();
            state.closed = true;
            state.records.len()
        };
        for index in 0..count {
            let (endpoints, count) = {
                let mut state = self.state.lock();
                let record = &mut state.records[index];
                if !record.occupied {
                    continue;
                }
                record.cancelled = true;
                let count = core::mem::take(&mut record.endpoint_count);
                if count != 0 {
                    record.error = RequestError::Cancelled as u32;
                    record.len = 0;
                }
                (record.endpoints, count)
            };
            for id in &endpoints[..count] {
                self.instance
                    .remove_endpoint(*id, super::registry::Removal::Close);
            }
        }
        drop(pop_guard);
        self.attachment.cancelled();
    }
    pub(super) fn is_retirable(&self) -> bool {
        let s = self.state.lock();
        s.closed
            && !s.records.iter().any(|r| r.occupied)
            && s.slots.iter().all(|s| *s == SlotState::Free)
    }
    pub(super) fn pop(&self, ptr: u64, mode: PopMode) -> Result<i64, i32> {
        let mut pop = self.pop.lock();
        let s = self.state.lock();
        // Prefix callers never observe the unused reply tail. Keep the header
        // initialized without clearing 4 KiB for each eight-byte block reply.
        // SAFETY: Integer-only PopOut has no padding; zero is valid for every
        // header field. The reply tail stays untouched for prefix callers.
        unsafe {
            core::ptr::write_bytes(
                (&mut **pop as *mut PopOut).cast::<u8>(),
                0,
                core::mem::offset_of!(PopOut, reply),
            );
        }
        let completion = s.completions.front().copied();
        if let Some(index) = completion {
            let r = &s.records[index];
            pop.request = r.sequence;
            pop.tag = r.tag;
            pop.error = r.error;
            pop.reply_len = r.len as u32;
            pop.reply[..r.len].copy_from_slice(&r.reply[..r.len]);
        }
        let n = s.returns.len().min(RETURN_BATCH);
        for i in 0..n {
            pop.returns[i] = s.returns[i];
        }
        pop.return_count = n as u32;
        pop.more_returns = (s.returns.len() > n) as u32;
        drop(s);
        // No record is consumed on a failed/partial copy. The caller must ignore
        // PopOut on EFAULT. Concurrent drains serialize with this bounded copy.
        if mode == PopMode::Prefix {
            let len = core::mem::offset_of!(PopOut, reply) + pop.reply_len as usize;
            self.instance.copy_to_record_prefix(ptr, &**pop, len)?;
        } else {
            let len = pop.reply_len as usize;
            pop.reply[len..].fill(0);
            self.instance.copy_to_record(ptr, &**pop)?;
        }
        let mut s = self.state.lock();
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
            s.free_records.push(index);
            s.records[index].endpoint_count = 0;
        }
        if n != 0 || completion.is_some() {
            s.notify_capacity_available(self);
        }
        Ok(completion.is_some() as i64)
    }
    pub(super) fn cancel(&self, sequence: u64) -> Result<(), i32> {
        let mut s = self.state.lock();
        let r = s
            .records
            .iter_mut()
            .find(|r| r.occupied && !r.done && r.sequence == sequence)
            .ok_or(ENOENT)?;
        r.cancelled = true;
        drop(s);
        self.attachment.cancelled();
        Ok(())
    }
    pub(super) fn bind(&self, line: u64, vcpu: u32) -> Result<(), i32> {
        let line = super::parse_line(line)?;
        let mut s = self.state.lock();
        s.armed = false;
        s.vcpu = vcpu;
        s.line = line;
        Ok(())
    }
    pub(super) fn take_events(&self) -> u32 {
        let mut s = self.state.lock();
        s.armed = false;
        core::mem::take(&mut s.events)
    }
    pub(super) fn rearm(&self, vcpu: u32, mode: RearmMode) -> bool {
        let mut s = self.state.lock();
        s.vcpu = vcpu;
        if mode == RearmMode::Acknowledge {
            s.events = 0;
        }
        s.armed =
            s.events == 0 && s.completions.is_empty() && s.returns.is_empty() && s.line.is_some();
        s.armed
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
    let w = wire_from_bytes::<P::Request>(bytes).map_err(TransferError::errno)?;
    P::Request::decode(&w, &mut DecodeCx { queue }).map_err(TransferError::errno)
}
