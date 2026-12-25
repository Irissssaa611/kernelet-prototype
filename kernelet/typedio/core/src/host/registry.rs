// SPDX-License-Identifier: MPL-2.0
//! Instance-scoped attachments, factory registration and service dispatch.
use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    mem::size_of,
    sync::atomic::{AtomicU64, Ordering},
};

use super::{
    Mutex, SpinLock,
    queue::{self, AcceptedRequest, EncodeCx, Queue},
    sys,
};
use crate::{Message, Protocol, TransferError, abi::*, wire_bytes};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Caller {
    pub instance: u64,
    pub attachment: u32,
}
/// Handler runs inline in accepted order. It may start I/O, but must never wait
/// for I/O or frontend progress. Use defer for blocking work. Destructors must be
/// non-sleeping: the final reference can be released in interrupt context.
pub trait Backend<P: Protocol>: Send + Sync + 'static {
    fn handle(&self, request: AcceptedRequest<P>);
    fn detached(&self, _caller: Caller) {}
}
trait Dispatch: Send + Sync {
    fn dispatch(&self, queue: &Arc<Queue>, index: usize, bytes: &[u8]) -> Result<(), i32>;
    fn detached(&self, caller: Caller);
}
struct Typed<P: Protocol, B: Backend<P>> {
    backend: B,
    protocol: core::marker::PhantomData<fn() -> P>,
}
impl<P: Protocol, B: Backend<P>> Dispatch for Typed<P, B> {
    fn dispatch(&self, q: &Arc<Queue>, index: usize, bytes: &[u8]) -> Result<(), i32> {
        let message = queue::decode::<P>(q, bytes)?;
        q.accept()?;
        self.backend
            .handle(AcceptedRequest::new(message, Arc::clone(q), index));
        Ok(())
    }
    fn detached(&self, caller: Caller) {
        self.backend.detached(caller);
    }
}
pub struct Attachment {
    pub(super) id: u32,
    protocol: u64,
    pub(super) digests: Digests,
    pub(super) request_len: usize,
    config: Vec<u8>,
    queue_limit: usize,
    backend: Box<dyn Dispatch>,
}
impl Attachment {
    pub fn new<P: Protocol, B: Backend<P>>(
        id: u32,
        backend: B,
        config: P::Config,
        queue_limit: usize,
    ) -> Result<Self, i32> {
        const {
            assert!(size_of::<<P::Config as Message>::Wire>() <= MAX_WIRE_SIZE);
            assert!(size_of::<<P::Request as Message>::Wire>() <= MAX_WIRE_SIZE);
            assert!(size_of::<<P::Reply as Message>::Wire>() <= MAX_WIRE_SIZE);
        }
        if queue_limit == 0 || queue_limit > MAX_QUEUES {
            return Err(EINVAL);
        }
        let wire = config
            .encode(&mut EncodeCx::default())
            .map_err(TransferError::errno)?;
        let mut bytes = queue::reserve_vec(size_of::<<P::Config as Message>::Wire>())?;
        bytes.extend_from_slice(wire_bytes::<P::Config>(&wire));
        Ok(Self {
            id,
            protocol: P::ID,
            request_len: size_of::<<P::Request as Message>::Wire>(),
            config: bytes,
            queue_limit,
            digests: Digests {
                config: P::Config::DIGEST,
                request: P::Request::DIGEST,
                reply: P::Reply::DIGEST,
            },
            backend: Box::try_new(Typed::<P, B> {
                backend,
                protocol: core::marker::PhantomData,
            })
            .map_err(|_| ENOMEM)?,
        })
    }
    pub(super) fn dispatch(&self, q: &Arc<Queue>, i: usize, bytes: &[u8]) -> Result<(), i32> {
        self.backend.dispatch(q, i, bytes)
    }
}
/// Factory parameters are validated host UAPI data, never wire message pointers.
pub type Factory = fn(attachment: u32, flags: u32, argument: u64) -> Result<Attachment, i32>;
pub struct Registry {
    factories: Vec<(u32, Factory)>,
}
impl Registry {
    pub fn new() -> Result<Self, i32> {
        Ok(Self {
            factories: queue::reserve_vec(MAX_ATTACHMENTS)?,
        })
    }
    pub fn register(&mut self, kind: u32, factory: Factory) -> Result<(), i32> {
        if self.factories.iter().any(|(k, _)| *k == kind) {
            return Err(EINVAL);
        }
        if self.factories.len() == MAX_ATTACHMENTS {
            return Err(ENOSPC);
        }
        self.factories.push((kind, factory));
        Ok(())
    }
    pub fn attach(
        &self,
        instance: &Arc<Instance>,
        kind: u32,
        flags: u32,
        argument: u64,
    ) -> Result<u32, i32> {
        let factory = self
            .factories
            .iter()
            .find(|(k, _)| *k == kind)
            .ok_or(EOPNOTSUPP)?
            .1;
        let _setup = instance.setup.lock();
        let id = {
            let s = instance.state.lock();
            if s.detached {
                return Err(ESHUTDOWN);
            }
            if s.attachments.len() == MAX_ATTACHMENTS {
                return Err(ENOSPC);
            }
            s.attachments.len() as u32
        };
        let attachment = Arc::try_new(factory(id, flags, argument)?).map_err(|_| ENOMEM)?;
        instance.state.lock().attachments.push(attachment);
        Ok(id)
    }
}
struct InstanceState {
    detached: bool,
    next_queue: u64,
    next_endpoint: u64,
    endpoints: Vec<(u64, Arc<super::pipe::Endpoint>, bool)>,
    attachments: Vec<Arc<Attachment>>,
    queues: Vec<(u64, Arc<Queue>)>,
}
pub struct Instance {
    id: u64,
    // Lock order: queue state -> route -> C inst lock. Detach clears route before
    // closing queues, and never calls backend code while holding any of these.
    route: SpinLock<usize>,
    setup: Mutex<()>,
    state: SpinLock<InstanceState>,
}
static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);
impl Instance {
    /// # Safety
    /// handle is a live klet_inst until detach returns; services stop before detach.
    pub unsafe fn new(handle: usize) -> Result<Arc<Self>, i32> {
        let id = NEXT_INSTANCE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| EOVERFLOW)?;
        Arc::try_new(Self {
            id,
            route: SpinLock::new(handle).map_err(TransferError::errno)?,
            setup: Mutex::new(()).map_err(TransferError::errno)?,
            state: SpinLock::new(InstanceState {
                detached: false,
                next_queue: 1,
                next_endpoint: PIPE_SOURCE,
                endpoints: queue::reserve_vec(MAX_ENDPOINTS)?,
                attachments: queue::reserve_vec(MAX_ATTACHMENTS)?,
                queues: queue::reserve_vec(MAX_QUEUES)?,
            })
            .map_err(TransferError::errno)?,
        })
        .map_err(|_| ENOMEM)
    }
    pub fn id(&self) -> u64 {
        self.id
    }
    pub fn detach(&self) {
        let _setup = self.setup.lock();
        *self.route.lock() = 0; // Synchronizes with every notification and pin.
        let (queues, attachments, endpoints) = {
            let mut s = self.state.lock();
            if s.detached {
                return;
            }
            s.detached = true;
            (
                core::mem::take(&mut s.queues),
                core::mem::take(&mut s.attachments),
                core::mem::take(&mut s.endpoints),
            )
        };
        drop(_setup);
        for (_, endpoint, _) in endpoints {
            endpoint.revoke();
        }
        for (_, q) in &queues {
            q.close();
        }
        for a in &attachments {
            a.backend.detached(Caller {
                instance: self.id,
                attachment: a.id,
            });
        }
        // Break registry->queue->instance cycles; leases and completers survive.
        drop(queues);
        drop(attachments);
    }
    pub(super) fn notify(&self, vcpu: u32, line: u32) {
        let route = self.route.lock();
        if *route != 0 {
            // SAFETY: route serializes detach and keeps the live C record accessible.
            unsafe { sys::tio_c_notify(*route, vcpu, line) }
        }
    }
    pub(super) fn pin(
        &self,
        paddr: u64,
        len: u64,
        max: u32,
        pages: &mut [usize],
    ) -> Result<usize, TransferError> {
        let route = self.route.lock();
        if *route == 0 {
            return Err(TransferError::Invalid);
        }
        // SAFETY: output has max entries; the C shim bounds, validates, locks and pins.
        let nr = unsafe { sys::tio_c_grant_pin(*route, paddr, len, max, pages.as_mut_ptr()) };
        if nr < 0 {
            Err(TransferError::Invalid)
        } else {
            Ok(nr as usize)
        }
    }
    pub(super) fn copy_from(&self, bytes: &mut [u8], ptr: u64) -> Result<(), i32> {
        let route = self.route.lock();
        if *route == 0 {
            return Err(ESHUTDOWN);
        }
        // SAFETY: C checks the source is within this instance, then uses nofault copy.
        if unsafe { sys::tio_c_copy_from(*route, bytes.as_mut_ptr(), ptr, bytes.len()) } == 0 {
            Ok(())
        } else {
            Err(EFAULT)
        }
    }
    fn copy_to(&self, ptr: u64, bytes: &[u8]) -> Result<(), i32> {
        let route = self.route.lock();
        if *route == 0 {
            return Err(ESHUTDOWN);
        }
        // SAFETY: C checks destination ownership before a bounded nofault copy.
        if unsafe { sys::tio_c_copy_to(*route, ptr, bytes.as_ptr(), bytes.len()) } == 0 {
            Ok(())
        } else {
            Err(EFAULT)
        }
    }
    pub(super) fn copy_to_record<T: Copy>(&self, ptr: u64, record: &T) -> Result<(), i32> {
        // SAFETY: Only fully initialized, padding-free ABI records are used here.
        let bytes =
            unsafe { core::slice::from_raw_parts((record as *const T).cast(), size_of::<T>()) };
        self.copy_to(ptr, bytes)
    }
    pub(super) fn register_endpoint(
        self: &Arc<Self>,
        endpoint: Arc<super::pipe::Endpoint>,
    ) -> Result<u64, TransferError> {
        let mut s = self.state.lock();
        if s.detached {
            return Err(TransferError::Invalid);
        }
        if s.endpoints.len() == MAX_ENDPOINTS || s.next_endpoint >= i64::MAX as u64 {
            return Err(TransferError::WouldBlock);
        }
        endpoint.transfer(self)?;
        let id = s.next_endpoint;
        s.next_endpoint += 1;
        s.endpoints.push((id, endpoint, false));
        Ok(id)
    }
    pub(super) fn publish_endpoints(&self, ids: &[u64]) {
        let mut s = self.state.lock();
        for id in ids {
            if let Some(entry) = s.endpoints.iter_mut().find(|(n, _, _)| n == id) {
                entry.2 = true;
            }
        }
    }
    pub(super) fn remove_endpoint(&self, id: u64, rollback: bool) {
        let removed = {
            let mut s = self.state.lock();
            s.endpoints
                .iter()
                .position(|(n, _, _)| *n == id)
                .map(|i| s.endpoints.swap_remove(i))
        };
        if let Some((_, e, published)) = removed {
            if !published {
                e.abort_delivery();
            }
            if rollback {
                e.rollback_transfer();
            }
        }
    }
    fn pipe_service(&self, vcpu: u32, op: u64, a: [u64; 4]) -> Result<i64, i32> {
        if a[3] != 0 {
            return Err(EINVAL);
        }
        let e = {
            let s = self.state.lock();
            s.endpoints
                .iter()
                .find(|(id, _, published)| *id == a[0] && *published)
                .ok_or(ENOENT)?
                .1
                .clone()
        };
        if op != PIPE_RESERVE && op != PIPE_COMMIT && a[2] != 0 {
            return Err(EINVAL);
        }
        match op {
            PIPE_RESERVE => {
                let reservation = e.reserve(usize::try_from(a[1]).map_err(|_| EINVAL)?)?;
                let out = reservation.unwrap_or_default();
                if let Err(error) = self.copy_to_record(a[2], &out) {
                    if reservation.is_some() {
                        let _ = e.finish(out.token, 0, true);
                    }
                    return Err(error);
                }
                Ok(i64::from(reservation.is_some()))
            }
            PIPE_COMMIT => {
                e.finish(a[1], usize::try_from(a[2]).map_err(|_| EINVAL)?, false)?;
                Ok(0)
            }
            PIPE_CANCEL => {
                e.finish(a[1], 0, true)?;
                Ok(0)
            }
            PIPE_SET_INTEREST => {
                e.set_interest(u32::try_from(a[1]).map_err(|_| EINVAL)?)?;
                Ok(0)
            }
            PIPE_READINESS => {
                self.copy_to_record(a[1], &e.readiness())?;
                Ok(0)
            }
            PIPE_CLOSE if a[1] == 0 => {
                e.close_idle()?;
                self.remove_endpoint(a[0], false);
                Ok(0)
            }
            BIND_IRQ => e.bind(a[1], vcpu),
            TAKE_EVENTS if a[1] == 0 => Ok(e.take_events() as i64),
            REARM if a[1] == 0 => Ok(i64::from(e.rearm(vcpu))),
            _ => Err(EINVAL),
        }
    }
    pub fn service(self: &Arc<Self>, vcpu: u32, op: u64, a: [u64; 4]) -> i64 {
        self.service_result(vcpu, op, a)
            .unwrap_or_else(|e| -(e as i64))
    }
    fn service_result(self: &Arc<Self>, vcpu: u32, op: u64, a: [u64; 4]) -> Result<i64, i32> {
        match op {
            DISCOVER => {
                if a[3] != 0 {
                    return Err(EINVAL);
                }
                let s = self.state.lock();
                let attachment = s
                    .attachments
                    .iter()
                    .filter(|v| v.protocol == a[0])
                    .nth(usize::try_from(a[1]).map_err(|_| EINVAL)?)
                    .ok_or(ENOENT)?;
                let info = DeviceInfo {
                    attachment: attachment.id,
                    abi_version: VERSION,
                    digests: attachment.digests,
                    config_len: attachment.config.len() as u32,
                    reserved: 0,
                };
                self.copy_to_record(a[2], &info)?;
                Ok(0)
            }
            GET_CONFIG => {
                if a[3] != 0 {
                    return Err(EINVAL);
                }
                let s = self.state.lock();
                let attachment = s
                    .attachments
                    .iter()
                    .find(|v| v.id as u64 == a[0])
                    .ok_or(ENOENT)?;
                if a[2] != attachment.config.len() as u64 {
                    return Err(EINVAL);
                }
                self.copy_to(a[1], &attachment.config)?;
                Ok(0)
            }
            OPEN_QUEUE => {
                if a[2] != 0 || a[3] != 0 {
                    return Err(EINVAL);
                }
                let _setup = self.setup.lock();
                let mut bytes = [0u8; size_of::<QueueOptions>()];
                self.copy_from(&mut bytes, a[1])?;
                // SAFETY: QueueOptions consists only of initialized integer fields.
                let options =
                    unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<QueueOptions>()) };
                let (attachment, id) = {
                    let s = self.state.lock();
                    if s.detached {
                        return Err(ESHUTDOWN);
                    }
                    let attachment = s
                        .attachments
                        .iter()
                        .find(|v| v.id as u64 == a[0])
                        .ok_or(ENOENT)?;
                    if s.queues.len() == MAX_QUEUES
                        || s.queues
                            .iter()
                            .filter(|(_, q)| q.caller.attachment == attachment.id)
                            .count()
                            >= attachment.queue_limit
                    {
                        return Err(ENOSPC);
                    }
                    if s.next_queue >= PIPE_SOURCE {
                        return Err(EOVERFLOW);
                    }
                    (Arc::clone(attachment), s.next_queue)
                };
                let q = Queue::new(Arc::clone(self), attachment, options)?;
                let mut s = self.state.lock();
                s.queues.push((id, q));
                s.next_queue += 1;
                Ok(id as i64)
            }
            PIPE_RESERVE | PIPE_COMMIT | PIPE_CANCEL | PIPE_SET_INTEREST | PIPE_CLOSE
            | PIPE_READINESS => self.pipe_service(vcpu, op, a),
            BIND_IRQ | TAKE_EVENTS | REARM if a[0] & PIPE_SOURCE != 0 => {
                self.pipe_service(vcpu, op, a)
            }
            _ => {
                let q = {
                    let s = self.state.lock();
                    Arc::clone(&s.queues.iter().find(|(id, _)| *id == a[0]).ok_or(ENOENT)?.1)
                };
                if op != SUBMIT && (a[2] != 0 || a[3] != 0) {
                    return Err(EINVAL);
                }
                match op {
                    SUBMIT => q.submit(a[1], a[2], a[3]),
                    POP => q.pop(a[1]),
                    CANCEL => q.cancel(a[1]),
                    BIND_IRQ => q.bind(a[1], vcpu),
                    CLOSE_QUEUE if a[1] == 0 => {
                        q.close();
                        Ok(0)
                    }
                    TAKE_EVENTS if a[1] == 0 => Ok(q.take_events()),
                    REARM if a[1] == 0 => Ok(q.rearm(vcpu)),
                    RETIRE_QUEUE if a[1] == 0 => {
                        if !q.retired() {
                            return Err(EBUSY);
                        }
                        let removed = {
                            let mut s = self.state.lock();
                            let i = s
                                .queues
                                .iter()
                                .position(|(id, _)| *id == a[0])
                                .ok_or(ENOENT)?;
                            s.queues.swap_remove(i)
                        };
                        drop(removed);
                        Ok(0)
                    }
                    _ => Err(EINVAL),
                }
            }
        }
    }
}
