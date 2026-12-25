// SPDX-License-Identifier: MPL-2.0
//! Retained host rings. Metadata is IRQ-safe; copies never hold its lock.
use alloc::{
    sync::{Arc, Weak},
    vec::Vec,
};
use core::{cell::UnsafeCell, marker::PhantomData};

use super::{DecodeCx, EncodeCx, Instance, SpinLock};
use crate::{Message, TransferError, abi::*};

/// Called under the pipe lock. Must not sleep, allocate, or reenter the pipe.
/// The Arc keeps the notifier and its wake target alive through the callback.
pub trait Notifier: Send + Sync {
    fn notify(&self);
}
struct Side {
    closed: bool,
    active: Option<(u64, usize)>,
    contended: bool,
    transferred: bool,
    interest: u32,
    events: u32,
    armed: bool,
    line: Option<u32>,
    vcpu: u32,
    instance: Option<Weak<Instance>>,
    notifier: Option<Arc<dyn Notifier>>,
}
impl Side {
    fn new() -> Self {
        Self {
            closed: false,
            active: None,
            contended: false,
            transferred: false,
            interest: 0,
            events: 0,
            armed: false,
            line: None,
            vcpu: 0,
            instance: None,
            notifier: None,
        }
    }
    fn publish(&mut self, event: u32) {
        let eligible = event & (self.interest | PIPE_PEER_CLOSED | PIPE_RESET | PIPE_LOCAL_CLOSED);
        if eligible == 0 {
            return;
        }
        self.events |= eligible;
        if let Some(n) = &self.notifier {
            n.notify();
        }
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
    fn retire(&mut self, side: usize) {
        let e = &mut self.sides[side];
        // The peer and PipeControl can retain the ring after this role is gone.
        // They must never publish to its released (and possibly reused) IRQ.
        e.line = None;
        e.armed = false;
        e.instance = None;
        e.notifier = None;
        e.interest = 0;
        e.events = 0;
        if !core::mem::replace(&mut e.closed, true) {
            self.sides[1 - side].publish(PIPE_PEER_CLOSED);
        }
    }
}
struct Pipe {
    storage: UnsafeCell<Vec<u8>>,
    capacity: usize,
    state: SpinLock<State>,
}
// SAFETY: Storage is fixed after construction. Locked reservations partition it
// into disjoint producer/consumer ranges; no references to storage escape.
unsafe impl Send for Pipe {}
// SAFETY: All payload access holds an exclusive role reservation, metadata a lock.
unsafe impl Sync for Pipe {}
impl Pipe {
    fn close(&self, side: usize) {
        let mut s = self.state.lock();
        if !s.sides[side].closed {
            s.sides[side].closed = true;
            s.sides[side].publish(PIPE_LOCAL_CLOSED);
            s.sides[1 - side].publish(PIPE_PEER_CLOSED);
        }
    }
    fn reset(&self) {
        let mut s = self.state.lock();
        if !s.reset {
            s.reset = true;
            s.used = 0;
            for e in &mut s.sides {
                e.publish(PIPE_RESET);
            }
        }
    }
    fn snapshot(&self, side: usize) -> PipeReadiness {
        let s = self.state.lock();
        PipeReadiness {
            bytes: if s.reset {
                0
            } else if side == 0 {
                (self.capacity - s.used) as u64
            } else {
                s.used as u64
            },
            flags: u32::from(s.sides[1 - side].closed)
                | (u32::from(s.reset) << 1)
                | (u32::from(s.sides[side].closed) << 2),
            reserved: 0,
        }
    }
}
pub(super) struct Endpoint {
    pipe: Arc<Pipe>,
    side: usize,
}
impl Drop for Endpoint {
    fn drop(&mut self) {
        self.pipe.state.lock().retire(self.side);
    }
}
impl Endpoint {
    pub(super) fn reserve(&self, limit: usize) -> Result<Option<PipeReservation>, i32> {
        if limit == 0 {
            return Err(EINVAL);
        }
        let mut s = self.pipe.state.lock();
        if s.reset {
            return Err(ECONNRESET);
        }
        if s.sides[self.side].closed || (self.side == 0 && s.sides[1].closed) {
            return Err(EPIPE);
        }
        if s.sides[self.side].active.is_some() {
            s.sides[self.side].contended = true;
            return Err(EBUSY);
        }
        let available = if self.side == 0 {
            self.pipe.capacity - s.used
        } else {
            s.used
        };
        if available == 0 {
            return if self.side == 1 && s.sides[0].closed {
                Ok(None)
            } else {
                Err(EAGAIN)
            };
        }
        let offset = if self.side == 0 {
            (s.head + s.used) & (self.pipe.capacity - 1)
        } else {
            s.head
        };
        let len = available.min(limit).min(self.pipe.capacity - offset);
        let token = s.next;
        s.next = s.next.checked_add(1).ok_or(EOVERFLOW)?;
        s.sides[self.side].active = Some((token, len));
        // SAFETY: Allocation is stable; the reservation retains it and grants a
        // disjoint range. No Rust references to payload are manufactured here.
        let address = unsafe { (*self.pipe.storage.get()).as_mut_ptr().add(offset) } as u64;
        Ok(Some(PipeReservation {
            address,
            len: len as u64,
            token,
        }))
    }
    pub(super) fn finish(&self, token: u64, bytes: usize, cancel: bool) -> Result<(), i32> {
        let mut s = self.pipe.state.lock();
        let (current, len) = s.sides[self.side].active.ok_or(EINVAL)?;
        if current != token {
            return Err(EINVAL);
        }
        s.sides[self.side].active = None;
        let result = if cancel {
            Ok(())
        } else if bytes > len {
            Err(EINVAL)
        } else if s.reset {
            Err(ECONNRESET)
        } else if s.sides[self.side].closed || (self.side == 0 && s.sides[1].closed) {
            Err(EPIPE)
        } else {
            Ok(())
        };
        if result.is_ok() && !cancel && bytes != 0 {
            if self.side == 0 {
                s.used += bytes;
            } else {
                s.used -= bytes;
                s.head = (s.head + bytes) & (self.pipe.capacity - 1);
            }
            s.sides[1 - self.side].publish(if self.side == 0 {
                PIPE_DATA_AVAILABLE
            } else {
                PIPE_SPACE_AVAILABLE
            });
        }
        if s.sides[self.side].contended {
            s.sides[self.side].contended = false;
            s.sides[self.side].publish(if self.side == 0 {
                PIPE_SPACE_AVAILABLE
            } else {
                PIPE_DATA_AVAILABLE
            });
        }
        result
    }
    pub(super) fn copy_tenant(&self, out: &mut PipeCopy) -> Result<(), i32> {
        if out.flags > 3
            || (out.flags & 1 != 0) != (self.side == 0)
            || out.flags == 3
            || out.bytes != 0
            || out.fault != 0
            || out.status != 0
        {
            return Err(EINVAL);
        }
        // Never allow the untrusted caller to name kernel memory as tenant data.
        if out.address >= 0x0000_8000_0000_0000 || out.len > 0x0000_8000_0000_0000 - out.address {
            return Err(EFAULT);
        }
        let Some(r) = self.reserve((out.len as usize).min(1024 * 1024))? else {
            out.fault = u64::MAX;
            return Ok(());
        };
        // SAFETY: The reservation retains and exclusively owns the host range;
        // the checked lower-half range is accessed by the tenant fault fixup shim.
        out.bytes = unsafe {
            super::sys::tio_c_pipe_tenant_copy(
                r.address,
                out.address,
                r.len as usize,
                self.side == 0,
                &mut out.fault,
            )
        } as u64;
        out.status = self
            .finish(
                r.token,
                if out.flags & 2 != 0 {
                    0
                } else {
                    out.bytes as usize
                },
                false,
            )
            .err()
            .unwrap_or(0);
        Ok(())
    }
    pub(super) fn close_idle(&self) -> Result<(), i32> {
        let mut s = self.pipe.state.lock();
        if s.sides[self.side].active.is_some() {
            return Err(EBUSY);
        }
        s.retire(self.side);
        Ok(())
    }
    pub(super) fn revoke(&self) {
        // Only after all carriers have stopped; there can be no remaining copy.
        let mut s = self.pipe.state.lock();
        s.sides[self.side].active = None;
        s.retire(self.side);
    }
    pub(super) fn transfer(&self, instance: &Arc<Instance>) -> Result<(), TransferError> {
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side];
        if e.active.is_some() || e.transferred || e.closed {
            return Err(TransferError::Invalid);
        }
        e.transferred = true;
        e.instance = Some(Arc::downgrade(instance));
        e.line = None;
        e.armed = false;
        e.notifier = None;
        Ok(())
    }
    pub(super) fn abort_delivery(&self) {
        self.pipe.reset();
    }
    pub(super) fn rollback_transfer(&self) {
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side];
        e.transferred = false;
        e.instance = None;
    }
    pub(super) fn bind(&self, line: u64, vcpu: u32) -> Result<i64, i32> {
        if line != UNBOUND && line >= 256 {
            return Err(EINVAL);
        }
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side];
        e.line = if line == UNBOUND {
            None
        } else {
            Some(line as u32)
        };
        e.vcpu = vcpu;
        e.armed = false;
        Ok(0)
    }
    pub fn take_events(&self) -> u32 {
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side];
        e.armed = false;
        core::mem::take(&mut e.events)
    }
    pub fn rearm(&self, vcpu: u32) -> bool {
        let mut s = self.pipe.state.lock();
        let e = &mut s.sides[self.side];
        e.vcpu = vcpu;
        e.armed = e.events == 0;
        e.armed
    }
    pub fn set_interest(&self, mask: u32) -> Result<(), i32> {
        let ordinary = if self.side == 0 {
            PIPE_SPACE_AVAILABLE
        } else {
            PIPE_DATA_AVAILABLE
        };
        if mask & !ordinary != 0 {
            return Err(EINVAL);
        }
        let mut s = self.pipe.state.lock();
        let ready = if self.side == 0 {
            s.used < self.pipe.capacity
        } else {
            s.used != 0
        };
        let e = &mut s.sides[self.side];
        let added = mask & !e.interest;
        e.interest = mask;
        e.armed = false;
        e.events &= mask | PIPE_PEER_CLOSED | PIPE_RESET | PIPE_LOCAL_CLOSED;
        if ready && added != 0 {
            e.publish(ordinary);
        }
        Ok(())
    }
    fn notifier(&self, n: Option<Arc<dyn Notifier>>) {
        self.pipe.state.lock().sides[self.side].notifier = n;
    }
    pub(super) fn readiness(&self) -> PipeReadiness {
        self.pipe.snapshot(self.side)
    }
}
pub struct Producer {
    endpoint: Arc<Endpoint>,
}
pub struct Consumer {
    endpoint: Arc<Endpoint>,
}
#[derive(Clone)]
pub struct PipeControl {
    pipe: Arc<Pipe>,
}
impl PipeControl {
    pub fn close_producer(&self) {
        self.pipe.close(0);
    }
    pub fn close_consumer(&self) {
        self.pipe.close(1);
    }
    pub fn reset(&self) {
        self.pipe.reset();
    }
    pub fn producer_readiness(&self) -> PipeReadiness {
        self.pipe.snapshot(0)
    }
    pub fn consumer_readiness(&self) -> PipeReadiness {
        self.pipe.snapshot(1)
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
    if !(4096..=MAX_PIPE_CAPACITY).contains(&capacity) || !capacity.is_power_of_two() {
        return Err(EINVAL);
    }
    let mut storage = Vec::new();
    storage.try_reserve_exact(capacity).map_err(|_| ENOMEM)?;
    storage.resize(capacity, 0);
    let pipe = Arc::try_new(Pipe {
        storage: UnsafeCell::new(storage),
        capacity,
        state: SpinLock::new(State {
            head: 0,
            used: 0,
            next: 1,
            reset: false,
            sides: [Side::new(), Side::new()],
        })
        .map_err(TransferError::errno)?,
    })
    .map_err(|_| ENOMEM)?;
    let producer = Arc::try_new(Endpoint {
        pipe: pipe.clone(),
        side: 0,
    })
    .map_err(|_| ENOMEM)?;
    let consumer = Arc::try_new(Endpoint {
        pipe: pipe.clone(),
        side: 1,
    })
    .map_err(|_| ENOMEM)?;
    Ok((
        Producer { endpoint: producer },
        Consumer { endpoint: consumer },
        PipeControl { pipe },
    ))
}
macro_rules! endpoint {
    ($name:ident,$producer:expr) => {
        impl $name {
            pub fn readiness(&self) -> PipeReadiness {
                self.endpoint.readiness()
            }
            pub fn set_interest(&self, mask: u32) -> Result<(), i32> {
                self.endpoint.set_interest(mask)
            }
            pub fn take_events(&self) -> u32 {
                self.endpoint.take_events()
            }
            pub fn rearm(&self) -> bool {
                self.endpoint.rearm(0)
            }
            pub fn set_notifier(&self, n: Option<Arc<dyn Notifier>>) {
                self.endpoint.notifier(n)
            }
            pub fn close(&self) {
                self.endpoint.pipe.close(self.endpoint.side)
            }
        }
        // SAFETY: Endpoint wires are eight initialized bytes; registration checks
        // ownership and active claims and is rolled back with the reply context.
        unsafe impl Message for $name {
            type Wire = [u8; 8];
            const DIGEST: u64 = endpoint_digest($producer);
            fn encode(&self, cx: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
                cx.endpoint(self.endpoint.clone()).map(u64::to_le_bytes)
            }
            fn decode(_: &Self::Wire, _: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
                Err(TransferError::Unsupported)
            }
        }
    };
}
endpoint!(Producer, true);
endpoint!(Consumer, false);
/// The borrow prevents concurrent host copies; forgetting it leaves the role busy.
pub struct Reservation<'a> {
    endpoint: &'a Endpoint,
    record: PipeReservation,
    progress: usize,
    done: bool,
    _exclusive: PhantomData<&'a mut ()>,
}
impl Reservation<'_> {
    pub fn len(&self) -> usize {
        self.record.len as usize
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn commit(mut self, bytes: usize) -> Result<(), i32> {
        if bytes > self.progress {
            return Err(EINVAL);
        }
        self.done = true;
        self.endpoint.finish(self.record.token, bytes, false)
    }
    pub fn cancel(mut self) {
        self.done = true;
        let _ = self.endpoint.finish(self.record.token, 0, true);
    }
}
impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self.endpoint.finish(self.record.token, 0, true);
        }
    }
}
pub struct ProducerReservation<'a>(Reservation<'a>);
pub struct ConsumerReservation<'a>(Reservation<'a>);
impl Producer {
    pub fn try_reserve(&mut self, limit: usize) -> Result<ProducerReservation<'_>, i32> {
        let record = self.endpoint.reserve(limit)?.ok_or(EPIPE)?;
        Ok(ProducerReservation(Reservation {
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
            ConsumerReservation(Reservation {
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
