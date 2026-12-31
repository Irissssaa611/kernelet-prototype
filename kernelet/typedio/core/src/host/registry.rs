// SPDX-License-Identifier: MPL-2.0

//! Instance-scoped attachments, factory registration and service dispatch.

use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::{
    mem::size_of,
    num::NonZeroUsize,
    sync::atomic::{AtomicU64, AtomicUsize, Ordering},
};

use super::{
    Mutex, SpinLock,
    queue::{self, AcceptedRequest, EncodeCx, Queue},
    sync::LockClass,
    sys,
};
use crate::{Message, Protocol, TransferError, abi::*, wire_bytes};

mod records {
    use super::*;

    /// # Safety
    /// Implementors contain only initialized integer bytes, with no padding.
    pub(in crate::host) unsafe trait AbiRecord: Copy + Sealed {}
    pub trait Sealed {}
    const _: () = assert!(size_of::<DeviceInfo>() == 40);
    impl Sealed for DeviceInfo {}
    // SAFETY: Integer-only C layout; asserted size equals the sum of field sizes.
    unsafe impl AbiRecord for DeviceInfo {}
    const _: () = assert!(size_of::<PopOut>() == MAX_METADATA_COPY);
    impl Sealed for PopOut {}
    // SAFETY: Integer-only C layout; asserted size equals the sum of field sizes.
    unsafe impl AbiRecord for PopOut {}
    const _: () = assert!(size_of::<PipeReservation>() == 24);
    impl Sealed for PipeReservation {}
    // SAFETY: Integer-only C layout; asserted size equals the sum of field sizes.
    unsafe impl AbiRecord for PipeReservation {}
    const _: () = assert!(size_of::<PipeReadiness>() == 16);
    impl Sealed for PipeReadiness {}
    // SAFETY: Integer-only C layout; asserted size equals the sum of field sizes.
    unsafe impl AbiRecord for PipeReadiness {}
    const _: () = assert!(size_of::<PipeCopy>() == 40);
    impl Sealed for PipeCopy {}
    // SAFETY: Integer-only C layout; asserted size equals the sum of field sizes.
    unsafe impl AbiRecord for PipeCopy {}
}

use records::AbiRecord;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Caller {
    pub instance: u64,
    pub attachment: u32,
}

/// Handler runs inline in accepted order. It may start I/O, but must never wait
/// for I/O or frontend progress. Use defer for blocking work. Destructors must be
/// non-sleeping: the final reference can be released in interrupt context.
pub trait Backend<P: Protocol>: Send + Sync + 'static {
    fn handle(&self, request: AcceptedRequest<P>);
    /// Reaps retained requests whose cancellation flag is set.
    ///
    /// Called after CANCEL or CLOSE_QUEUE, without framework locks. May race
    /// with handle (including before insertion), completion, and other callbacks.
    /// Must be bounded, non-sleeping, and allocation-free. Backends retaining
    /// requests must check cancellation while serializing insertion with this
    /// callback. The default leaves cancellation to normal backend completion.
    fn cancelled(&self) {}
    fn detached(&self, _caller: Caller) {}
}

trait Dispatch: Send + Sync {
    fn dispatch(&self, queue: &Arc<Queue>, index: usize, bytes: &[u8]) -> Result<(), i32>;
    fn cancelled(&self);
    fn detached(&self, caller: Caller);
}

struct Typed<P: Protocol, B: Backend<P>> {
    backend: B,
    protocol: core::marker::PhantomData<fn() -> P>,
}

impl<P: Protocol, B: Backend<P>> Dispatch for Typed<P, B> {
    fn dispatch(&self, queue: &Arc<Queue>, index: usize, bytes: &[u8]) -> Result<(), i32> {
        let message = queue::decode::<P>(queue, bytes)?;
        queue.accept()?;
        self.backend
            .handle(AcceptedRequest::new(message, Arc::clone(queue), index));
        Ok(())
    }

    fn cancelled(&self) {
        self.backend.cancelled();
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
        let mut bytes = super::try_vec_with_capacity(size_of::<<P::Config as Message>::Wire>())?;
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
    pub(super) fn cancelled(&self) {
        self.backend.cancelled();
    }
    pub(super) fn dispatch(&self, queue: &Arc<Queue>, i: usize, bytes: &[u8]) -> Result<(), i32> {
        self.backend.dispatch(queue, i, bytes)
    }
}

/// Factory parameters are validated host UAPI data, never wire message pointers.
pub type Factory = fn(attachment: u32, flags: u32, argument: u64) -> Result<Attachment, i32>;
struct FactoryEntry {
    kind: u32,
    factory_fn: Factory,
}

pub struct Registry {
    factories: Vec<FactoryEntry>,
}

impl Registry {
    pub fn new() -> Result<Self, i32> {
        Ok(Self {
            factories: super::try_vec_with_capacity(MAX_ATTACHMENTS)?,
        })
    }

    pub fn register(&mut self, kind: u32, factory_fn: Factory) -> Result<(), i32> {
        if self.factories.iter().any(|entry| entry.kind == kind) {
            return Err(EINVAL);
        }
        if self.factories.len() == MAX_ATTACHMENTS {
            return Err(ENOSPC);
        }
        self.factories.push(FactoryEntry { kind, factory_fn });
        Ok(())
    }

    pub fn attach(
        &self,
        instance: &Arc<Instance>,
        kind: u32,
        flags: u32,
        argument: u64,
    ) -> Result<u32, i32> {
        let factory_fn = self
            .factories
            .iter()
            .find(|entry| entry.kind == kind)
            .ok_or(EOPNOTSUPP)?
            .factory_fn;
        let _setup = instance.setup.lock();
        let id = {
            let state = instance.state.lock();
            if state.detached {
                return Err(ESHUTDOWN);
            }
            if state.attachments.len() == MAX_ATTACHMENTS {
                return Err(ENOSPC);
            }
            state.attachments.len() as u32
        };
        let attachment = Arc::try_new(factory_fn(id, flags, argument)?).map_err(|_| ENOMEM)?;
        instance.state.lock().attachments.push(attachment);
        Ok(id)
    }
}

struct InstanceState {
    detached: bool,
    next_queue: u64,
    next_endpoint: u64,
    attachments: Vec<Arc<Attachment>>,
    queues: Vec<QueueEntry>,
}

struct QueueEntry {
    id: u64,
    queue: Arc<Queue>,
}

struct EndpointEntry {
    id: u64,
    endpoint: Arc<super::pipe::Endpoint>,
    is_published: bool,
}

type EndpointSlot = SpinLock<Option<EndpointEntry>>;
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Removal {
    Close,
    Rollback,
}

pub struct Instance {
    id: u64,
    // Service calls stop before detach. Unlike notifications, synchronous copies
    // need no shared routing lock to keep the C instance alive.
    service_handle: AtomicUsize,
    endpoints: Vec<EndpointSlot>,
    // Lock hierarchy (an arrow permits nesting): setup/pop mutex -> queue state
    // -> instance state -> endpoint slot -> pipe state -> route -> C grant/IRQ locks.
    // Queue and instance state need not nest today. C inst->lock is NEVER acquired
    // beneath any IRQ-disabling lock: guest copies run after dropping all of them.
    // Allocation, backend callbacks, and host pipe notifiers run outside those
    // spinlocks. Pipe notifiers remain bounded, allocation-free and non-sleeping;
    // they must not reenter direction/router mutexes held by their caller.
    // Detach clears route, drops setup/state, then closes queues and calls back.
    route: SpinLock<Option<NonZeroUsize>>,
    setup: Mutex<()>,
    state: SpinLock<InstanceState>,
}

static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);
impl Instance {
    pub fn service(self: &Arc<Self>, vcpu: u32, op: u64, args: [u64; 4]) -> i64 {
        self.service_result(vcpu, op, args)
            .unwrap_or_else(|endpoint| -(endpoint as i64))
    }

    /// # Safety
    /// `handle` is a live `klet_inst` until detach returns. Before calling detach,
    /// every carrier must stop: no service or access to a `PIPE_RESERVE` range may
    /// remain in progress, and none may start afterwards.
    pub unsafe fn new(handle: usize) -> Result<Arc<Self>, i32> {
        let id = NEXT_INSTANCE
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
            .map_err(|_| EOVERFLOW)?;
        let mut endpoints = super::try_vec_with_capacity(MAX_ENDPOINTS)?;
        for _ in 0..MAX_ENDPOINTS {
            endpoints.push(SpinLock::new_with_class(None, LockClass::Endpoint)?);
        }
        Arc::try_new(Self {
            id,
            service_handle: AtomicUsize::new(handle),
            endpoints,
            route: SpinLock::new_with_class(NonZeroUsize::new(handle), LockClass::Route)?,
            setup: Mutex::new_with_class((), LockClass::Setup)?,
            state: SpinLock::new_with_class(
                InstanceState {
                    detached: false,
                    next_queue: 1,
                    next_endpoint: PIPE_SOURCE,
                    attachments: super::try_vec_with_capacity(MAX_ATTACHMENTS)?,
                    queues: super::try_vec_with_capacity(MAX_QUEUES)?,
                },
                LockClass::Instance,
            )?,
        })
        .map_err(|_| ENOMEM)
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn detach(&self) {
        let _setup = self.setup.lock();
        *self.route.lock() = None; // Synchronizes with every notification and pin.
        self.service_handle.store(0, Ordering::Release);
        let (queues, attachments) = {
            let mut state = self.state.lock();
            if state.detached {
                return;
            }
            state.detached = true;
            (
                core::mem::take(&mut state.queues),
                core::mem::take(&mut state.attachments),
            )
        };
        drop(_setup);
        for slot in &self.endpoints {
            let removed = slot.lock().take();
            if let Some(entry) = removed {
                entry.endpoint.revoke();
            }
        }
        for entry in &queues {
            entry.queue.close();
        }
        for args in &attachments {
            args.backend.detached(Caller {
                instance: self.id,
                attachment: args.id,
            });
        }
        // Break registry->queue->instance cycles; leases and completers survive.
        drop(queues);
        drop(attachments);
    }
    pub(super) fn notify(&self, vcpu: u32, line: u32) {
        let route = self.route.lock();
        if let Some(route) = *route {
            // SAFETY: The route guard excludes detach during the bounded IRQ-safe call.
            unsafe { sys::tio_c_notify(route.get(), vcpu, line) }
        }
    }
    pub(super) fn pin(
        &self,
        paddr: u64,
        len: u64,
        pages: &mut [usize],
    ) -> Result<usize, TransferError> {
        let max = u32::try_from(pages.len()).map_err(|_| TransferError::Invalid)?;
        let route = self.route.lock();
        let handle = route.ok_or(TransferError::Invalid)?;
        // SAFETY: output has max entries; the C shim bounds, validates, locks and pins.
        let nr = unsafe { sys::tio_c_grant_pin(handle.get(), paddr, len, max, pages.as_mut_ptr()) };
        if nr < 0 {
            Err(TransferError::Invalid)
        } else {
            Ok(nr as usize)
        }
    }

    fn service_handle(&self) -> Result<usize, i32> {
        NonZeroUsize::new(self.service_handle.load(Ordering::Acquire))
            .map(NonZeroUsize::get)
            .ok_or(ESHUTDOWN)
    }
    pub(super) fn copy_from(&self, bytes: &mut [u8], ptr: u64) -> Result<(), i32> {
        let route = self.service_handle()?;
        // SAFETY: The constructor requires services to stop before detach; this
        // synchronous caller retains the C instance. C checks ownership and faults.
        if unsafe { sys::tio_c_copy_from(route, bytes.as_mut_ptr(), ptr, bytes.len()) } == 0 {
            Ok(())
        } else {
            Err(EFAULT)
        }
    }

    fn copy_to(&self, ptr: u64, bytes: &[u8]) -> Result<(), i32> {
        let route = self.service_handle()?;
        // SAFETY: Services stop before detach by the constructor contract. C checks
        // destination ownership before a bounded nofault copy.
        if unsafe { sys::tio_c_copy_to(route, ptr, bytes.as_ptr(), bytes.len()) } == 0 {
            Ok(())
        } else {
            Err(EFAULT)
        }
    }
    pub(super) fn copy_to_record<T: AbiRecord>(&self, ptr: u64, record: &T) -> Result<(), i32> {
        self.copy_to_record_prefix(ptr, record, size_of::<T>())
    }
    pub(super) fn copy_to_record_prefix<T: AbiRecord>(
        &self,
        ptr: u64,
        record: &T,
        len: usize,
    ) -> Result<(), i32> {
        assert!(len <= size_of::<T>());
        // SAFETY: AbiRecord is sealed to integer-only, padding-free records audited above.
        let bytes =
            unsafe { core::slice::from_raw_parts((record as *const T).cast(), size_of::<T>()) };
        self.copy_to(ptr, &bytes[..len])
    }

    fn endpoint_slot(&self, id: u64) -> &EndpointSlot {
        &self.endpoints[id as usize % MAX_ENDPOINTS]
    }
    pub(super) fn register_endpoint(
        self: &Arc<Self>,
        endpoint: Arc<super::pipe::Endpoint>,
    ) -> Result<u64, TransferError> {
        // Declared before guards so a displaced host notifier drops after them.
        let mut _notifier = None;
        let mut state = self.state.lock();
        if state.detached {
            return Err(TransferError::Invalid);
        }
        // Registration is cold and serialized. The low bits select a slot;
        // the entire monotonic ID is checked so a stale handle cannot reach reuse.
        for _ in 0..MAX_ENDPOINTS {
            if state.next_endpoint >= i64::MAX as u64 {
                break;
            }
            let id = state.next_endpoint;
            state.next_endpoint += 1;
            let mut slot = self.endpoint_slot(id).lock();
            if slot.is_none() {
                _notifier = endpoint.transfer(self)?;
                *slot = Some(EndpointEntry {
                    id,
                    endpoint,
                    is_published: false,
                });
                return Ok(id);
            }
        }
        Err(TransferError::WouldBlock)
    }
    pub(super) fn publish_endpoints(&self, ids: &[u64]) {
        for id in ids {
            let mut slot = self.endpoint_slot(*id).lock();
            if let Some(entry) = slot.as_mut().filter(|endpoint| endpoint.id == *id) {
                entry.is_published = true;
            }
        }
    }
    pub(super) fn remove_endpoint(&self, id: u64, removal: Removal) {
        let removed = {
            let mut slot = self.endpoint_slot(id).lock();
            if slot.as_ref().is_some_and(|endpoint| endpoint.id == id) {
                slot.take()
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            if !entry.is_published {
                entry.endpoint.abort_delivery();
            }
            if removal == Removal::Rollback {
                entry.endpoint.rollback_transfer();
            }
        }
    }

    fn pipe_service(&self, vcpu: u32, op: u64, args: [u64; 4]) -> Result<i64, i32> {
        if args[3] != 0 {
            return Err(EINVAL);
        }
        let endpoint = {
            let slot = self.endpoint_slot(args[0]).lock();
            slot.as_ref()
                .filter(|entry| entry.id == args[0] && entry.is_published)
                .ok_or(ENOENT)?
                .endpoint
                .clone()
        };
        if !matches!(op, PIPE_RESERVE | PIPE_COMMIT | PIPE_REQUEST) && args[2] != 0 {
            return Err(EINVAL);
        }
        match op {
            PIPE_COPY => {
                let mut bytes = [0u8; size_of::<PipeCopy>()];
                self.copy_from(&mut bytes, args[1])?;
                // SAFETY: PipeCopy contains only initialized integer fields.
                let mut out =
                    unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<PipeCopy>()) };
                endpoint.copy_tenant(&mut out)?;
                self.copy_to_record(args[1], &out)?;
                Ok(0)
            }
            PIPE_RESERVE => {
                let reservation =
                    endpoint.reserve(usize::try_from(args[1]).map_err(|_| EINVAL)?)?;
                let out = reservation.unwrap_or_default();
                if let Err(error) = self.copy_to_record(args[2], &out) {
                    if reservation.is_some() {
                        let _ = endpoint.cancel(out.token);
                    }
                    return Err(error);
                }
                Ok(i64::from(reservation.is_some()))
            }
            PIPE_COMMIT => {
                endpoint.commit(args[1], usize::try_from(args[2]).map_err(|_| EINVAL)?)?;
                Ok(0)
            }
            PIPE_CANCEL => {
                endpoint.cancel(args[1])?;
                Ok(0)
            }
            PIPE_REQUEST => {
                endpoint.request(
                    u32::try_from(args[1]).map_err(|_| EINVAL)?,
                    usize::try_from(args[2]).map_err(|_| EINVAL)?,
                    vcpu,
                )?;
                Ok(0)
            }
            PIPE_READINESS => {
                self.copy_to_record(args[1], &endpoint.readiness())?;
                Ok(0)
            }
            PIPE_CLOSE if args[1] == 0 => {
                endpoint.close_idle()?;
                self.remove_endpoint(args[0], Removal::Close);
                Ok(0)
            }
            BIND_IRQ => endpoint.bind(args[1], vcpu).map(|()| 0),
            TAKE_EVENTS if args[1] == TAKE_EVENTS_DISARM => Ok(endpoint.take_events() as i64),
            TAKE_EVENTS if args[1] == TAKE_EVENTS_REARM => {
                Ok(endpoint.take_events_rearm(vcpu) as i64)
            }
            REARM if args[1] == REARM_CHECK => Ok(i64::from(endpoint.rearm(vcpu))),
            _ => Err(EINVAL),
        }
    }

    fn service_result(self: &Arc<Self>, vcpu: u32, op: u64, args: [u64; 4]) -> Result<i64, i32> {
        match op {
            DISCOVER => self.discover(args),
            GET_CONFIG => self.get_config(args),
            OPEN_QUEUE => self.open_queue(args),
            PIPE_RESERVE | PIPE_COMMIT | PIPE_CANCEL | PIPE_REQUEST | PIPE_CLOSE
            | PIPE_READINESS | PIPE_COPY => self.pipe_service(vcpu, op, args),
            BIND_IRQ | TAKE_EVENTS | REARM if args[0] & PIPE_SOURCE != 0 => {
                self.pipe_service(vcpu, op, args)
            }
            _ => self.queue_service(vcpu, op, args),
        }
    }

    fn discover(self: &Arc<Self>, args: [u64; 4]) -> Result<i64, i32> {
        if args[3] != 0 {
            return Err(EINVAL);
        }
        let state = self.state.lock();
        let attachment = state
            .attachments
            .iter()
            .filter(|v| v.protocol == args[0])
            .nth(usize::try_from(args[1]).map_err(|_| EINVAL)?)
            .ok_or(ENOENT)?;
        let info = DeviceInfo {
            attachment: attachment.id,
            abi_version: VERSION,
            digests: attachment.digests,
            config_len: attachment.config.len() as u32,
            reserved: 0,
        };
        drop(state);
        self.copy_to_record(args[2], &info)?;
        Ok(0)
    }

    fn get_config(self: &Arc<Self>, args: [u64; 4]) -> Result<i64, i32> {
        if args[3] != 0 {
            return Err(EINVAL);
        }
        let state = self.state.lock();
        let attachment = state
            .attachments
            .iter()
            .find(|v| v.id as u64 == args[0])
            .ok_or(ENOENT)?;
        if args[2] != attachment.config.len() as u64 {
            return Err(EINVAL);
        }
        let attachment = Arc::clone(attachment);
        drop(state);
        self.copy_to(args[1], &attachment.config)?;
        Ok(0)
    }

    fn open_queue(self: &Arc<Self>, args: [u64; 4]) -> Result<i64, i32> {
        if args[2] != 0 || args[3] != 0 {
            return Err(EINVAL);
        }
        let _setup = self.setup.lock();
        let mut bytes = [0u8; size_of::<QueueOptions>()];
        self.copy_from(&mut bytes, args[1])?;
        // SAFETY: QueueOptions consists only of initialized integer fields.
        let options = unsafe { core::ptr::read_unaligned(bytes.as_ptr().cast::<QueueOptions>()) };
        let (attachment, id) = {
            let state = self.state.lock();
            if state.detached {
                return Err(ESHUTDOWN);
            }
            let attachment = state
                .attachments
                .iter()
                .find(|v| v.id as u64 == args[0])
                .ok_or(ENOENT)?;
            if state.queues.len() == MAX_QUEUES
                || state
                    .queues
                    .iter()
                    .filter(|entry| entry.queue.caller.attachment == attachment.id)
                    .count()
                    >= attachment.queue_limit
            {
                return Err(ENOSPC);
            }
            if state.next_queue >= PIPE_SOURCE {
                return Err(EOVERFLOW);
            }
            (Arc::clone(attachment), state.next_queue)
        };
        let queue = Queue::new(Arc::clone(self), attachment, options)?;
        let mut state = self.state.lock();
        state.queues.push(QueueEntry { id, queue });
        state.next_queue += 1;
        Ok(id as i64)
    }

    fn queue_service(self: &Arc<Self>, vcpu: u32, op: u64, args: [u64; 4]) -> Result<i64, i32> {
        let queue = {
            let state = self.state.lock();
            Arc::clone(
                &state
                    .queues
                    .iter()
                    .find(|entry| entry.id == args[0])
                    .ok_or(ENOENT)?
                    .queue,
            )
        };
        let uses_a2 = matches!(op, SUBMIT | POP);
        let uses_a3 = op == SUBMIT;
        if (!uses_a2 && args[2] != 0) || (!uses_a3 && args[3] != 0) {
            return Err(EINVAL);
        }
        match op {
            SUBMIT => queue.submit(args[1], args[2], args[3]),
            POP => queue.pop(args[1], queue::PopMode::try_from(args[2])?),
            CANCEL => queue.cancel(args[1]).map(|()| 0),
            BIND_IRQ => queue.bind(args[1], vcpu).map(|()| 0),
            CLOSE_QUEUE if args[1] == 0 => {
                queue.close();
                Ok(0)
            }
            TAKE_EVENTS if args[1] == TAKE_EVENTS_DISARM => Ok(i64::from(queue.take_events())),
            REARM => Ok(i64::from(
                queue.rearm(vcpu, queue::RearmMode::try_from(args[1])?),
            )),
            RETIRE_QUEUE if args[1] == 0 => {
                if !queue.is_retirable() {
                    return Err(EBUSY);
                }
                let removed = {
                    let mut state = self.state.lock();
                    let i = state
                        .queues
                        .iter()
                        .position(|entry| entry.id == args[0])
                        .ok_or(ENOENT)?;
                    state.queues.swap_remove(i)
                };
                drop(removed);
                Ok(0)
            }
            _ => Err(EINVAL),
        }
    }
}
