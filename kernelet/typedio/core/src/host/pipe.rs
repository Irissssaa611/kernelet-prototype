// SPDX-License-Identifier: MPL-2.0

//! Retained host rings. Metadata is IRQ-safe; copies never hold its lock.
//! Lock hierarchy and notifier requirements are documented beside `Instance`.

use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{
    cell::UnsafeCell,
    marker::PhantomData,
    num::NonZeroUsize,
    ops::{Deref, DerefMut},
};

use super::{DecodeCx, EncodeCx, Instance, SpinLock, sync::LockClass};
use crate::{Message, TransferError, abi::*};

pub struct PipeEnd<const IS_PRODUCER: bool> {
    endpoint: Arc<Endpoint>,
}

pub type Producer = PipeEnd<true>;
pub type Consumer = PipeEnd<false>;
#[derive(Clone)]
pub struct PipeControl {
    pipe: Arc<Pipe>,
}

impl PipeControl {
    pub fn close_producer(&self) {
        self.pipe.close(Role::Producer);
    }

    pub fn close_consumer(&self) {
        self.pipe.close(Role::Consumer);
    }

    pub fn reset(&self) {
        self.pipe.reset();
    }

    pub fn producer_readiness(&self) -> PipeReadiness {
        self.pipe.snapshot(Role::Producer)
    }

    pub fn consumer_readiness(&self) -> PipeReadiness {
        self.pipe.snapshot(Role::Consumer)
    }

    pub fn request_producer(&self, threshold: usize) -> Result<(), i32> {
        self.pipe.request(Role::Producer, threshold, 0)
    }

    pub fn request_consumer(&self, threshold: usize) -> Result<(), i32> {
        self.pipe.request(Role::Consumer, threshold, 0)
    }

    pub fn is_closed(&self) -> bool {
        let s = self.pipe.state.lock();
        s.reset || s.sides.iter().all(|e| e.closed)
    }
}

/// Creates a charged ring in process context using the current accounting scope.
/// Capacity must be a power of two, 4 KiB through 16 MiB. All later metadata
/// operations are bounded and allocate nothing. Last free uses the allocator's
/// preallocated deferred-free record, including from interrupt context.
pub fn create_pipe(capacity: usize) -> Result<(Producer, Consumer, PipeControl), i32> {
    if !(crate::abi::PAGE_SIZE..=MAX_PIPE_CAPACITY).contains(&capacity)
        || !capacity.is_power_of_two()
    {
        return Err(EINVAL);
    }
    let mut storage = super::try_vec_with_capacity(capacity)?;
    storage.resize(capacity, 0);
    let pipe = Arc::try_new(Pipe {
        storage: UnsafeCell::new(storage),
        capacity,
        state: SpinLock::new_with_class(
            State {
                head: 0,
                used: 0,
                next: 1,
                reset: false,
                sides: [Side::new(), Side::new()],
            },
            LockClass::Pipe,
        )?,
    })
    .map_err(|_| ENOMEM)?;
    let producer = Arc::try_new(Endpoint {
        pipe: pipe.clone(),
        side: Role::Producer,
    })
    .map_err(|_| ENOMEM)?;
    let consumer = Arc::try_new(Endpoint {
        pipe: pipe.clone(),
        side: Role::Consumer,
    })
    .map_err(|_| ENOMEM)?;
    Ok((
        Producer { endpoint: producer },
        Consumer { endpoint: consumer },
        PipeControl { pipe },
    ))
}

/// Called after releasing pipe metadata, possibly in interrupt context.
/// Must remain bounded, non-sleeping, and allocation-free.
/// Direction mutexes or the router mutex may still be held; do not reenter them.
/// The `Arc` keeps the notifier and its wake target alive through the callback.
pub trait Notifier: Send + Sync {
    fn notify(&self);
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum Role {
    Producer,
    Consumer,
}

impl Role {
    fn peer(self) -> Self {
        match self {
            Self::Producer => Self::Consumer,
            Self::Consumer => Self::Producer,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

struct Side {
    closed: bool,
    active: Option<(u64, usize)>,
    transferred: bool,
    // Multiple waiters share the minimum outstanding byte threshold.
    threshold: Option<NonZeroUsize>,
    events: u32,
    armed: bool,
    line: Option<u32>,
    vcpu: u32,
    instance: Option<Weak<Instance>>,
    notifier: Option<Arc<dyn Notifier>>,
    // Taken by Mutation before unlocking; never retained between operations.
    pending_notifier: Option<Arc<dyn Notifier>>,
}

impl Side {
    fn new() -> Self {
        Self {
            closed: false,
            active: None,
            transferred: false,
            threshold: None,
            events: 0,
            armed: false,
            line: None,
            vcpu: 0,
            instance: None,
            notifier: None,
            pending_notifier: None,
        }
    }

    fn publish(&mut self, event: u32) {
        self.events |= event;
        self.pending_notifier = self.notifier.clone();
        self.deliver();
    }

    fn deliver(&mut self) {
        if self.armed {
            self.armed = false;
            if let (Some(line), Some(instance)) =
                (self.line, self.instance.as_ref().and_then(Weak::upgrade))
            {
                instance.notify(self.vcpu, line);
            }
        }
    }
}

struct State {
    head: usize,
    used: usize,
    next: u64,
    reset: bool,
    sides: [Side; 2],
}

impl State {
    // Call only under the same lock as registration and position updates.
    fn check_request(&mut self, side: Role, capacity: usize) {
        let bytes = if side == Role::Producer {
            capacity - self.used
        } else {
            self.used
        };
        let e = &mut self.sides[side.index()];
        if e.threshold
            .is_some_and(|threshold| bytes >= threshold.get())
            && e.active.is_none()
            && !self.reset
        {
            e.threshold = None;
            e.publish(if side == Role::Producer {
                PIPE_SPACE_AVAILABLE
            } else {
                PIPE_DATA_AVAILABLE
            });
        }
    }

    fn retire(&mut self, side: Role) -> Option<Arc<dyn Notifier>> {
        let e = &mut self.sides[side.index()];
        // The peer and PipeControl can retain the ring after this role is gone.
        // They must never publish to its released (and possibly reused) IRQ.
        e.line = None;
        e.armed = false;
        e.instance = None;
        let notifier = e.notifier.take();
        e.threshold = None;
        e.events = 0;
        if !core::mem::replace(&mut e.closed, true) {
            self.sides[side.peer().index()].threshold = None;
            self.sides[side.peer().index()].publish(PIPE_PEER_CLOSED);
        }
        notifier
    }
}

struct Pipe {
    storage: UnsafeCell<Vec<u8>>,
    capacity: usize,
    state: SpinLock<State>,
}

// Publication captures at most one notifier per role. Release the existing
// metadata guard before callbacks, without allocation or another lock. Read-only
// operations use the ordinary guard and do not inspect notification storage.
struct Mutation<'a>(Option<super::sync::Guard<'a, State, false>>);

impl Deref for Mutation<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        self.0.as_ref().unwrap()
    }
}

impl DerefMut for Mutation<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.0.as_mut().unwrap()
    }
}

impl Drop for Mutation<'_> {
    fn drop(&mut self) {
        let mut state = self.0.take().unwrap();
        let notifications = [
            state.sides[0].pending_notifier.take(),
            state.sides[1].pending_notifier.take(),
        ];
        drop(state);
        for notifier in notifications.into_iter().flatten() {
            notifier.notify();
        }
    }
}

// SAFETY: All payload access holds an exclusive role reservation, metadata a lock.
unsafe impl Sync for Pipe {}
impl Pipe {
    fn mutate(&self) -> Mutation<'_> {
        Mutation(Some(self.state.lock()))
    }

    fn request(&self, side: Role, threshold: usize, vcpu: u32) -> Result<(), i32> {
        if threshold > self.capacity {
            return Err(EINVAL);
        }
        let mut s = self.mutate();
        let terminal = (u32::from(s.sides[side.peer().index()].closed) * PIPE_PEER_CLOSED)
            | (u32::from(s.reset) * PIPE_RESET)
            | (u32::from(s.sides[side.index()].closed) * PIPE_LOCAL_CLOSED);
        let e = &mut s.sides[side.index()];
        // Concurrent callers share one request. Never postpone an older waiter.
        e.threshold = match (e.threshold, NonZeroUsize::new(threshold)) {
            (Some(old), Some(new)) => Some(old.min(new)),
            (_, new) => new,
        };
        e.vcpu = vcpu;
        e.armed = true;
        if threshold != 0 && terminal != 0 {
            e.threshold = None;
            e.publish(terminal);
        } else {
            s.check_request(side, self.capacity);
        }
        let e = &mut s.sides[side.index()];
        if e.events != 0 {
            e.deliver();
        }
        Ok(())
    }

    fn close(&self, side: Role) {
        let mut s = self.mutate();
        if !s.sides[side.index()].closed {
            s.sides[side.index()].closed = true;
            s.sides[side.index()].threshold = None;
            s.sides[side.peer().index()].threshold = None;
            s.sides[side.index()].publish(PIPE_LOCAL_CLOSED);
            s.sides[side.peer().index()].publish(PIPE_PEER_CLOSED);
        }
    }

    fn reset(&self) {
        let mut s = self.mutate();
        if !s.reset {
            s.reset = true;
            s.used = 0;
            for e in &mut s.sides {
                e.threshold = None;
                e.publish(PIPE_RESET);
            }
        }
    }

    fn snapshot(&self, side: Role) -> PipeReadiness {
        let s = self.state.lock();
        PipeReadiness {
            bytes: if s.reset {
                0
            } else if side == Role::Producer {
                (self.capacity - s.used) as u64
            } else {
                s.used as u64
            },
            flags: (u32::from(s.sides[side.peer().index()].closed) * READY_PEER_CLOSED)
                | (u32::from(s.reset) * READY_RESET)
                | (u32::from(s.sides[side.index()].closed) * READY_LOCAL_CLOSED),
            capacity: self.capacity as u32,
        }
    }
}
pub(super) struct Endpoint {
    pipe: Arc<Pipe>,
    side: Role,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let notifier = self.pipe.mutate().retire(self.side);
        drop(notifier);
    }
}

enum ClaimRelease {
    Commit(usize),
    Cancel,
}

impl Endpoint {
    pub(super) fn commit(&self, token: u64, bytes: usize) -> Result<(), i32> {
        self.release_claim(token, ClaimRelease::Commit(bytes))
    }
    pub(super) fn cancel(&self, token: u64) -> Result<(), i32> {
        self.release_claim(token, ClaimRelease::Cancel)
    }

    pub(super) fn reserve(&self, limit: usize) -> Result<Option<PipeReservation>, i32> {
        if limit == 0 {
            return Err(EINVAL);
        }
        let mut s = self.pipe.state.lock();
        if s.reset {
            return Err(ECONNRESET);
        }
        if s.sides[self.side.index()].closed
            || (self.side == Role::Producer && s.sides[Role::Consumer.index()].closed)
        {
            return Err(EPIPE);
        }
        if s.sides[self.side.index()].active.is_some() {
            return Err(EBUSY);
        }
        let available = if self.side == Role::Producer {
            self.pipe.capacity - s.used
        } else {
            s.used
        };
        if available == 0 {
            return if self.side == Role::Consumer && s.sides[Role::Producer.index()].closed {
                Ok(None)
            } else {
                Err(EAGAIN)
            };
        }
        let offset = if self.side == Role::Producer {
            (s.head + s.used) & (self.pipe.capacity - 1)
        } else {
            s.head
        };
        let len = available.min(limit).min(self.pipe.capacity - offset);
        let token = s.next;
        s.next = s.next.checked_add(1).ok_or(EOVERFLOW)?;
        s.sides[self.side.index()].active = Some((token, len));
        // SAFETY: Allocation is stable; the reservation retains it and grants a
        // disjoint range. No Rust references to payload are manufactured here.
        let address = unsafe { (*self.pipe.storage.get()).as_mut_ptr().add(offset) } as u64;
        Ok(Some(PipeReservation {
            address,
            len: len as u64,
            token,
        }))
    }

    fn release_claim(&self, token: u64, release: ClaimRelease) -> Result<(), i32> {
        let mut s = self.pipe.mutate();
        let (current, len) = s.sides[self.side.index()].active.ok_or(EINVAL)?;
        if current != token {
            return Err(EINVAL);
        }
        s.sides[self.side.index()].active = None;
        let (bytes, cancel) = match release {
            ClaimRelease::Commit(bytes) => (bytes, false),
            ClaimRelease::Cancel => (0, true),
        };
        let result = if cancel {
            Ok(())
        } else if bytes > len {
            Err(EINVAL)
        } else if s.reset {
            Err(ECONNRESET)
        } else if s.sides[self.side.index()].closed
            || (self.side == Role::Producer && s.sides[Role::Consumer.index()].closed)
        {
            Err(EPIPE)
        } else {
            Ok(())
        };
        if result.is_ok() && !cancel && bytes != 0 {
            if self.side == Role::Producer {
                s.used += bytes;
            } else {
                s.used -= bytes;
                s.head = (s.head + bytes) & (self.pipe.capacity - 1);
            }
            s.check_request(self.side.peer(), self.pipe.capacity);
        }
        // A request made while a reservation is busy must wait for its release.
        s.check_request(self.side, self.pipe.capacity);
        result
    }
    pub(super) fn copy_tenant(&self, out: &mut PipeCopy) -> Result<(), i32> {
        if out.flags & !(PIPE_COPY_PRODUCE | PIPE_COPY_PEEK) != 0
            || (out.flags & PIPE_COPY_PRODUCE != 0) != (self.side == Role::Producer)
            || out.flags == (PIPE_COPY_PRODUCE | PIPE_COPY_PEEK)
            || out.bytes != 0
            || out.fault != 0
            || out.status != 0
        {
            return Err(EINVAL);
        }
        // Never allow the untrusted caller to name kernel memory as tenant data.
        if out.address >= TENANT_USER_END || out.len > TENANT_USER_END - out.address {
            return Err(EFAULT);
        }
        let Some(r) = self.reserve((out.len as usize).min(PIPE_COPY_MAX_BYTES))? else {
            out.fault = PIPE_COPY_NO_FAULT;
            return Ok(());
        };
        // SAFETY: The reservation retains and exclusively owns the host range;
        // the checked lower-half range is accessed by the tenant fault fixup shim.
        out.bytes = unsafe {
            super::sys::tio_c_pipe_tenant_copy(
                r.address,
                out.address,
                r.len as usize,
                self.side == Role::Producer,
                &mut out.fault,
            )
        } as u64;
        out.status = self
            .commit(
                r.token,
                if out.flags & PIPE_COPY_PEEK != 0 {
                    0
                } else {
                    out.bytes as usize
                },
            )
            .err()
            .unwrap_or(0);
        Ok(())
    }
    pub(super) fn close_idle(&self) -> Result<(), i32> {
        let mut s = self.pipe.mutate();
        if s.sides[self.side.index()].active.is_some() {
            return Err(EBUSY);
        }
        let notifier = s.retire(self.side);
        drop(s);
        drop(notifier);
        Ok(())
    }
    pub(super) fn revoke(&self) {
        // Only after all carriers have stopped; there can be no remaining copy.
        let mut s = self.pipe.mutate();
        s.sides[self.side.index()].active = None;
        let notifier = s.retire(self.side);
        drop(s);
        drop(notifier);
    }
    pub(super) fn transfer(
        &self,
        instance: &Arc<Instance>,
    ) -> Result<Option<Arc<dyn Notifier>>, TransferError> {
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side.index()];
        if e.active.is_some() || e.transferred || e.closed {
            return Err(TransferError::Invalid);
        }
        e.transferred = true;
        e.threshold = None;
        e.events &= PIPE_PEER_CLOSED | PIPE_RESET | PIPE_LOCAL_CLOSED;
        e.instance = Some(Arc::downgrade(instance));
        e.line = None;
        e.armed = false;
        let notifier = e.notifier.take();
        Ok(notifier)
    }
    pub(super) fn abort_delivery(&self) {
        self.pipe.reset();
    }
    pub(super) fn rollback_transfer(&self) {
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side.index()];
        e.transferred = false;
        e.instance = None;
    }
    pub(super) fn bind(&self, line: u64, vcpu: u32) -> Result<(), i32> {
        let line = super::parse_line(line)?;
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side.index()];
        e.line = line;
        e.vcpu = vcpu;
        e.armed = false;
        Ok(())
    }
    pub(super) fn take_events(&self) -> u32 {
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side.index()];
        e.armed = false;
        core::mem::take(&mut e.events)
    }
    pub(super) fn rearm(&self, vcpu: u32) -> bool {
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side.index()];
        e.vcpu = vcpu;
        e.armed = e.events == 0;
        e.armed
    }
    pub(super) fn take_events_rearm(&self, vcpu: u32) -> u32 {
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side.index()];
        let events = core::mem::take(&mut e.events);
        e.vcpu = vcpu;
        e.armed = true;
        // Do not change demand: a task may have requested it since the IRQ.
        events
    }
    pub(super) fn request(&self, mask: u32, threshold: usize, vcpu: u32) -> Result<(), i32> {
        let ordinary = if self.side == Role::Producer {
            PIPE_SPACE_AVAILABLE
        } else {
            PIPE_DATA_AVAILABLE
        };
        if mask & !ordinary != 0 || (mask == 0) != (threshold == 0) {
            return Err(EINVAL);
        }
        self.pipe.request(self.side, threshold, vcpu)
    }

    fn set_notifier(&self, n: Option<Arc<dyn Notifier>>) {
        let old = core::mem::replace(
            &mut self.pipe.state.lock().sides[self.side.index()].notifier,
            n,
        );
        drop(old);
    }
    pub(super) fn readiness(&self) -> PipeReadiness {
        self.pipe.snapshot(self.side)
    }
}

impl<const IS_PRODUCER: bool> PipeEnd<IS_PRODUCER> {
    pub fn readiness(&self) -> PipeReadiness {
        self.endpoint.readiness()
    }

    /// Requests one notification; satisfaction consumes demand. Zero cancels
    /// demand and arms delivery without clearing already latched events.
    pub fn request(&self, threshold: usize) -> Result<(), i32> {
        self.endpoint.pipe.request(self.endpoint.side, threshold, 0)
    }

    pub fn take_events_rearm(&self) -> u32 {
        self.endpoint.take_events_rearm(0)
    }

    pub fn take_events(&self) -> u32 {
        self.endpoint.take_events()
    }

    pub fn rearm(&self) -> bool {
        self.endpoint.rearm(0)
    }

    pub fn set_notifier(&self, n: Option<Arc<dyn Notifier>>) {
        self.endpoint.set_notifier(n)
    }

    pub fn close(&self) {
        self.endpoint.pipe.close(self.endpoint.side)
    }
}

// SAFETY: Endpoint wires are eight initialized bytes; registration checks
// ownership and active claims and is rolled back with the reply context.
unsafe impl<const IS_PRODUCER: bool> Message for PipeEnd<IS_PRODUCER> {
    type Wire = [u8; 8];
    const DIGEST: u64 = endpoint_role_digest(if IS_PRODUCER {
        EndpointRole::Producer
    } else {
        EndpointRole::Consumer
    });
    fn encode(&self, cx: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
        cx.endpoint(self.endpoint.clone()).map(u64::to_le_bytes)
    }

    fn decode(_: &Self::Wire, _: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
        Err(TransferError::Unsupported)
    }
}

/// The borrow prevents concurrent host copies; forgetting it leaves the role busy.
struct Reservation<'a> {
    endpoint: &'a Endpoint,
    record: PipeReservation,
    progress: usize,
    done: bool,
    _exclusive: PhantomData<&'a mut ()>,
}

impl Reservation<'_> {
    fn len(&self) -> usize {
        self.record.len as usize
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn commit(mut self, bytes: usize) -> Result<(), i32> {
        if bytes > self.progress {
            return Err(EINVAL);
        }
        self.done = true;
        self.endpoint.commit(self.record.token, bytes)
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.endpoint.cancel(self.record.token);
        }
    }
}

pub struct PipeEndReservation<'a, const IS_PRODUCER: bool>(Reservation<'a>);
pub type ProducerReservation<'a> = PipeEndReservation<'a, true>;
pub type ConsumerReservation<'a> = PipeEndReservation<'a, false>;
impl Producer {
    pub fn try_reserve(&mut self, limit: usize) -> Result<ProducerReservation<'_>, i32> {
        let record = self.endpoint.reserve(limit)?.ok_or(EPIPE)?;
        Ok(PipeEndReservation(Reservation {
            endpoint: &self.endpoint,
            record,
            progress: 0,
            done: false,
            _exclusive: PhantomData,
        }))
    }
}

impl Consumer {
    pub fn try_reserve(&mut self, limit: usize) -> Result<Option<ConsumerReservation<'_>>, i32> {
        Ok(self.endpoint.reserve(limit)?.map(|record| {
            PipeEndReservation(Reservation {
                endpoint: &self.endpoint,
                record,
                progress: 0,
                done: false,
                _exclusive: PhantomData,
            })
        }))
    }
}

impl ProducerReservation<'_> {
    pub fn produce(&mut self, bytes: &[u8]) -> usize {
        let r = &mut self.0;
        let n = bytes.len().min(r.len() - r.progress);
        // SAFETY: This reservation uniquely owns this free range until finalization.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                (r.record.address as *mut u8).add(r.progress),
                n,
            )
        };
        r.progress += n;
        n
    }

    /// Copies from a Linux userspace address; faults return the successful prefix.
    pub fn produce_from_user(&mut self, address: u64, len: usize) -> usize {
        let r = &mut self.0;
        let n = len.min(r.len() - r.progress);
        // SAFETY: Destination is exclusively reserved; C validates userspace source.
        let copied = unsafe {
            super::sys::tio_c_pipe_user_copy(r.record.address + r.progress as u64, address, n, true)
        };
        r.progress += copied;
        copied
    }
}

impl ConsumerReservation<'_> {
    pub fn consume(&mut self, bytes: &mut [u8]) -> usize {
        let r = &mut self.0;
        let n = bytes.len().min(r.len() - r.progress);
        // SAFETY: Published bytes remain exclusively reserved until finalization.
        unsafe {
            core::ptr::copy_nonoverlapping(
                (r.record.address as *const u8).add(r.progress),
                bytes.as_mut_ptr(),
                n,
            )
        };
        r.progress += n;
        n
    }

    pub fn consume_to_user(&mut self, address: u64, len: usize) -> usize {
        let r = &mut self.0;
        let n = len.min(r.len() - r.progress);
        // SAFETY: Source is retained and reserved; C validates userspace destination.
        let copied = unsafe {
            super::sys::tio_c_pipe_user_copy(
                r.record.address + r.progress as u64,
                address,
                n,
                false,
            )
        };
        r.progress += copied;
        copied
    }
}

impl<const IS_PRODUCER: bool> PipeEndReservation<'_, IS_PRODUCER> {
    pub fn commit(self, bytes: usize) -> Result<(), i32> {
        self.0.commit(bytes)
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
