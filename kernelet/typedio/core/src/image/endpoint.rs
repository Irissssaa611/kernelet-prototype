// SPDX-License-Identifier: MPL-2.0

//! Move-only pipe roles and bounded views of retained host storage.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use ostd::{
    Error,
    irq::IrqLine,
    mm::{FallibleVmRead, FallibleVmWrite, Infallible, VmReader, VmWriter},
    sync::{LocalIrqDisabled, SpinLock},
};

use super::{TransportError, service};
use crate::{DecodeCx, EncodeCx, Message, TransferError, abi};

struct Endpoint {
    id: u64,
    closed: AtomicBool,
    binding: SpinLock<Option<IrqLine>, LocalIrqDisabled>,
}

impl Endpoint {
    // Only scalar operations are accepted here; pointer-bearing operations
    // must cross call_raw with an explicit safety justification.
    fn call(&self, op: u64, args: [u64; 3]) -> Result<u64, TransportError> {
        if !matches!(
            op,
            abi::TAKE_EVENTS | abi::REARM | abi::PIPE_REQUEST | abi::PIPE_COMMIT | abi::PIPE_CANCEL
        ) {
            return Err(TransportError(abi::EINVAL));
        }
        // SAFETY: These operations have no image pointers or new frame loans.
        unsafe { self.call_raw(op, args) }
    }

    /// # Safety
    /// Pointer arguments must satisfy the operation's exact ABI storage contract.
    unsafe fn call_raw(&self, op: u64, args: [u64; 3]) -> Result<u64, TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(TransportError(abi::EPIPE));
        }
        {
            // SAFETY: call_raw forwards its caller's pointer and retention guarantees.
            unsafe { service(op, [self.id, args[0], args[1], args[2]]) }
        }
    }

    fn close(&self) -> Result<(), TransportError> {
        if self.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        // A forgotten reservation keeps the host role alive until instance teardown.
        // In particular, never invalidate its mapping by force.
        {
            // SAFETY: The operation contains only scalar handles and flags.
            unsafe { service(abi::PIPE_CLOSE, [self.id, 0, 0, 0]) }
        }?;
        self.closed.store(true, Ordering::Release);
        let binding = self.binding.lock().take();
        drop(binding);
        Ok(())
    }
}

/// A metadata-only handle, suitable for IRQ callbacks and socket polling.
/// It cannot reserve storage or extend the lifetime of an open role.
#[derive(Clone)]
pub struct PipeObserver(Arc<Endpoint>);
impl PipeObserver {
    pub fn readiness(&self) -> abi::PipeReadiness {
        let mut out = abi::PipeReadiness::default();
        // SAFETY: out is a live exclusive PipeReadiness output for this call.
        if unsafe {
            self.0
                .call_raw(abi::PIPE_READINESS, [&mut out as *mut _ as u64, 0, 0])
        }
        .is_err()
        {
            out.flags = abi::READY_LOCAL_CLOSED;
        }
        out
    }

    pub fn take_events(&self) -> u32 {
        self.0
            .call(abi::TAKE_EVENTS, [abi::TAKE_EVENTS_DISARM, 0, 0])
            .unwrap_or(0) as u32
    }

    pub fn take_events_rearm(&self) -> u32 {
        self.0
            .call(abi::TAKE_EVENTS, [abi::TAKE_EVENTS_REARM, 0, 0])
            .unwrap_or(0) as u32
    }

    /// Requests one event and arms delivery; concurrent requests use the minimum.
    /// Satisfaction consumes the request, so callers must renew it for later events.
    /// A zero threshold cancels outstanding demand.
    pub fn request(&self, mask: u32, threshold: usize) -> Result<(), TransportError> {
        self.0
            .call(abi::PIPE_REQUEST, [mask as u64, threshold as u64, 0])
            .map(|_| ())
    }

    pub fn rearm_irq(&self) -> bool {
        self.0
            .call(abi::REARM, [abi::REARM_CHECK, 0, 0])
            .unwrap_or(1)
            != 0
    }
}

pub struct Producer(Option<Arc<Endpoint>>);
pub struct Consumer(Option<Arc<Endpoint>>);
macro_rules! endpoint {
    ($name:ident, $producer:expr) => {
        impl $name {
            fn inner(&self) -> &Arc<Endpoint> {
                self.0
                    .as_ref()
                    .expect("discard-only endpoint cannot be used")
            }
            pub fn observer(&self) -> PipeObserver {
                PipeObserver(self.inner().clone())
            }
            pub fn readiness(&self) -> abi::PipeReadiness {
                self.observer().readiness()
            }
            pub fn bind_irq(&self, line: &IrqLine) -> Result<(), TransportError> {
                if self.inner().closed.load(Ordering::Acquire) {
                    return Err(TransportError(abi::EPIPE));
                }
                {
                    // SAFETY: The operation contains only scalar handles and flags.
                    unsafe { service(abi::BIND_IRQ, [self.inner().id, line.num() as u64, 0, 0]) }
                }?;
                *self.inner().binding.lock() = Some(line.clone());
                Ok(())
            }
            /// Requests one event; satisfaction consumes demand. `(0, 0)` cancels it.
            pub fn request(&self, mask: u32, threshold: usize) -> Result<(), TransportError> {
                self.observer().request(mask, threshold)
            }
            pub fn take_events(&self) -> u32 {
                self.observer().take_events()
            }
            pub fn rearm_irq(&self) -> bool {
                self.observer().rearm_irq()
            }
            pub fn close(&mut self) -> Result<(), TransportError> {
                self.inner().close()
            }
        }
        impl Drop for $name {
            fn drop(&mut self) {
                if self.0.is_none() {
                    return;
                }
                if self.inner().close().is_err() {
                    // A forgotten claim may keep storage alive, but it must not
                    // keep publishing interrupts after this image role is gone.
                    let _ = {
                        // SAFETY: The operation contains only scalar handles and flags.
                        unsafe { service(abi::BIND_IRQ, [self.inner().id, abi::UNBOUND, 0, 0]) }
                    };
                    self.inner().closed.store(true, Ordering::Release);
                    let binding = self.inner().binding.lock().take();
                    drop(binding);
                }
            }
        }
        // SAFETY: The host validates endpoint ownership on every operation. The
        // padding-free wire and digest are identical on both sides. Views are only
        // constructed after a successful host reservation, never from wire bytes.
        unsafe impl Message for $name {
            type Wire = [u8; core::mem::size_of::<abi::EndpointDescriptor>()];
            const DIGEST: u64 = abi::endpoint_role_digest(if $producer {
                abi::EndpointRole::Producer
            } else {
                abi::EndpointRole::Consumer
            });
            fn encode(&self, _: &mut EncodeCx<'_>) -> Result<Self::Wire, TransferError> {
                Err(TransferError::Unsupported)
            }
            fn decode(wire: &Self::Wire, cx: &mut DecodeCx<'_>) -> Result<Self, TransferError> {
                let id = u64::from_le_bytes(*wire);
                if id & abi::PIPE_SOURCE == 0 || id > i64::MAX as u64 {
                    return Err(TransferError::Invalid);
                }
                if cx.discard {
                    // Closed-queue cleanup runs in IRQ context: close every role
                    // without allocating a metadata handle, then finish decoding.
                    let _ = {
                        // SAFETY: The operation contains only scalar handles and flags.
                        unsafe { service(abi::PIPE_CLOSE, [id, 0, 0, 0]) }
                    };
                    return Ok(Self(None));
                }
                Ok(Self(Some(Arc::new(Endpoint {
                    id,
                    closed: AtomicBool::new(false),
                    binding: SpinLock::new(None),
                }))))
            }
        }
    };
}
endpoint!(Producer, true);
endpoint!(Consumer, false);

struct Reservation<'a> {
    endpoint: &'a Endpoint,
    record: abi::PipeReservation,
    progress: usize,
    done: bool,
}

impl<'a> Reservation<'a> {
    fn new(endpoint: &'a Endpoint, limit: usize) -> Result<Option<Self>, TransportError> {
        let mut record = abi::PipeReservation::default();
        // SAFETY: record is an exclusive live PipeReservation output.
        let present = unsafe {
            endpoint.call_raw(
                abi::PIPE_RESERVE,
                [limit as u64, &mut record as *mut _ as u64, 0],
            )
        }?;
        if present == 0 {
            return Ok(None);
        }
        // Host storage is trusted, retained, disjoint, and fully backed until
        // finalization. Catch ABI mismatches before constructing a memory view.
        assert!(present == 1 && record.len > 0 && record.len <= limit as u64);
        assert!(record.address >= ostd::mm::KERNEL_VADDR_RANGE.start as u64);
        assert!(record.address.checked_add(record.len).is_some());
        Ok(Some(Self {
            endpoint,
            record,
            progress: 0,
            done: false,
        }))
    }
    // Callbacks can replace a covariant view, so validate its complete suffix
    // before changing the reservation's trusted cursor.
    fn advance(&mut self, cursor: usize, left: usize) -> Result<usize, (Error, usize)> {
        let start = self.record.address as usize + self.progress;
        let len = self.record.len as usize - self.progress;
        let done =
            super::cursor::progress(start, len, cursor, left).ok_or((Error::InvalidArgs, 0))?;
        self.progress += done;
        Ok(done)
    }

    fn commit(mut self, bytes: usize) -> Result<(), TransportError> {
        if bytes > self.progress {
            return Err(TransportError(abi::EINVAL));
        }
        self.done = true;
        self.endpoint
            .call(abi::PIPE_COMMIT, [self.record.token, bytes as u64, 0])
            .map(|_| ())
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if !self.done {
            let _ = self
                .endpoint
                .call(abi::PIPE_CANCEL, [self.record.token, 0, 0]);
        }
    }
}

pub struct ProducerReservation<'a>(Reservation<'a>);
pub struct ConsumerReservation<'a>(Reservation<'a>);
impl Producer {
    pub fn try_reserve(&mut self, limit: usize) -> Result<ProducerReservation<'_>, TransportError> {
        Reservation::new(self.inner(), limit)?
            .map(ProducerReservation)
            .ok_or(TransportError(abi::EPIPE))
    }
}

impl Consumer {
    pub fn try_reserve(
        &mut self,
        limit: usize,
    ) -> Result<Option<ConsumerReservation<'_>>, TransportError> {
        Ok(Reservation::new(self.inner(), limit)?.map(ConsumerReservation))
    }
}

impl ProducerReservation<'_> {
    pub fn produce(&mut self, src: &mut VmReader) -> Result<usize, (Error, usize)> {
        self.produce_with(|dst| src.read_fallible(dst))
    }

    pub fn produce_with<F>(&mut self, transfer: F) -> Result<usize, (Error, usize)>
    where
        F: for<'a> FnOnce(&mut VmWriter<'a, Infallible>) -> Result<usize, (Error, usize)>,
    {
        let r = &mut self.0;
        let len = r.record.len as usize - r.progress;
        // SAFETY: The active exclusive reservation retains this disjoint host
        // range. The callback cannot retain the view past the call; advance
        // validates its resulting range before updating the trusted progress.
        let mut view = unsafe {
            VmWriter::from_kernel_space((r.record.address as usize + r.progress) as *mut u8, len)
        };
        let result = transfer(&mut view);
        let done = r.advance(view.cursor().addr(), view.avail())?;
        match result {
            Ok(_) => Ok(done),
            Err((error, _)) => Err((error, done)),
        }
    }

    pub fn len(&self) -> usize {
        self.0.record.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn commit(self, bytes: usize) -> Result<(), TransportError> {
        self.0.commit(bytes)
    }
}

impl ConsumerReservation<'_> {
    pub fn consume(&mut self, dst: &mut VmWriter) -> Result<usize, (Error, usize)> {
        self.consume_with(|src| dst.write_fallible(src))
    }

    pub fn consume_with<F>(&mut self, transfer: F) -> Result<usize, (Error, usize)>
    where
        F: for<'a> FnOnce(&mut VmReader<'a, Infallible>) -> Result<usize, (Error, usize)>,
    {
        let r = &mut self.0;
        let len = r.record.len as usize - r.progress;
        // SAFETY: The active reservation retains this published range, excluding
        // reuse until commit/cancel. The callback cannot retain its view, and
        // advance validates its range before updating the trusted progress.
        let mut view = unsafe {
            VmReader::from_kernel_space((r.record.address as usize + r.progress) as *const u8, len)
        };
        let result = transfer(&mut view);
        let done = r.advance(view.cursor().addr(), view.remain())?;
        match result {
            Ok(_) => Ok(done),
            Err((error, _)) => Err((error, done)),
        }
    }

    pub fn len(&self) -> usize {
        self.0.record.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn commit(self, bytes: usize) -> Result<(), TransportError> {
        self.0.commit(bytes)
    }
}

/// # Safety
/// The range must come from a live view in the active user address space,
/// readable for production or exclusively writable for consumption.
unsafe fn copy_tenant(
    endpoint: &Endpoint,
    address: usize,
    len: usize,
    flags: u32,
) -> Result<usize, TransportError> {
    // Bytes that earlier calls of this loop moved. Once some have moved, a
    // later failure ends the transfer with that progress, and the caller's
    // next attempt reports the failure.
    let mut total = 0;
    loop {
        let mut out = abi::PipeCopy {
            address: (address + total) as u64,
            len: (len - total) as u64,
            flags,
            ..Default::default()
        };
        // SAFETY: out is a live exclusive PipeCopy; its address/length come
        // from the caller's live VmReader/Writer in the current address space.
        if let Err(error) =
            unsafe { endpoint.call_raw(abi::PIPE_COPY, [&mut out as *mut _ as u64, 0, 0]) }
        {
            return short_or_error(total, error);
        }
        if out.status != 0 && (flags & abi::PIPE_COPY_PRODUCE != 0 || out.bytes == 0) {
            return short_or_error(total, TransportError(out.status));
        }
        total += out.bytes as usize;
        // The copy stopped at the end of the pipe's contiguous bytes or space,
        // or at the end of the user range. A peek releases no bytes, so a
        // second call would copy the same bytes again.
        if out.fault == abi::PIPE_COPY_NO_FAULT
            || total == len
            || (flags & abi::PIPE_COPY_PEEK != 0 && total != 0)
        {
            return Ok(total);
        }
        // The copy stopped at a page that is not present. Resolve the fault
        // and continue, so that a transfer is short only when the pipe is
        // full or empty, as a socket's caller expects.
        // SAFETY: The caller supplies a live VmReader/Writer in the active space,
        // and the copy stopped at the fault address, `address + total`.
        // PIPE_COPY finalized the claim before returning, so fault handling
        // cannot strand a reservation.
        if !unsafe { ostd::typed_io::resolve_copy_fault(address + total, out.fault) } {
            return short_or_error(total, TransportError(abi::EFAULT));
        }
    }
}

impl Producer {
    /// Copies into one contiguous pipe range from kernel or user memory.
    /// Resolvable user faults are handled between host calls; a later failure
    /// returns the committed prefix, or an error if no bytes moved.
    pub fn produce(&mut self, src: &mut VmReader) -> Result<usize, TransportError> {
        if src.remain() == 0 {
            return Ok(0);
        }
        if src.cursor().addr() >= ostd::mm::KERNEL_VADDR_RANGE.start {
            return self.reserve_and_produce(src.remain(), |dst| src.read_fallible(dst));
        }
        // SAFETY: src retains the readable user range for the entire copy.
        let n = unsafe {
            copy_tenant(
                self.inner(),
                src.cursor().addr(),
                src.remain(),
                abi::PIPE_COPY_PRODUCE,
            )
        }?;
        src.skip(n);
        Ok(n)
    }
}

impl Consumer {
    /// Copies one contiguous pipe range into kernel or user memory.
    /// Resolvable user faults are handled between host calls.
    /// A peek releases no bytes.
    pub fn consume(&mut self, dst: &mut VmWriter, peek: bool) -> Result<usize, TransportError> {
        if dst.avail() == 0 {
            return Ok(0);
        }
        if dst.cursor().addr() >= ostd::mm::KERNEL_VADDR_RANGE.start {
            return self.reserve_and_consume(dst.avail(), peek, |src| dst.write_fallible(src));
        }
        // SAFETY: dst retains exclusive access to the user range for the copy.
        let n = unsafe {
            copy_tenant(
                self.inner(),
                dst.cursor().addr(),
                dst.avail(),
                if peek { abi::PIPE_COPY_PEEK } else { 0 },
            )
        }?;
        dst.skip(n);
        Ok(n)
    }
}

// Receiving bytes already copied to the caller counts as progress even if the
// host rejects finalization. Sending requires a successful publication.
fn finish_copy(
    reservation: Reservation<'_>,
    copied: usize,
    peek: bool,
    receiving: bool,
) -> Result<usize, TransportError> {
    let committed = reservation.commit(if peek { 0 } else { copied });
    if receiving && copied != 0 {
        return Ok(copied);
    }
    committed?;
    if copied == 0 {
        Err(TransportError(abi::EFAULT))
    } else {
        Ok(copied)
    }
}

impl Producer {
    /// Copies into one reservation and publishes the copied prefix.
    pub fn reserve_and_produce<F>(
        &mut self,
        limit: usize,
        copy_fn: F,
    ) -> Result<usize, TransportError>
    where
        F: for<'a> FnOnce(&mut VmWriter<'a, Infallible>) -> Result<usize, (Error, usize)>,
    {
        if limit == 0 {
            return Ok(0);
        }
        let mut reservation = self.try_reserve(limit)?;
        let copied = match reservation.produce_with(copy_fn) {
            Ok(n) | Err((_, n)) => n,
        };
        finish_copy(reservation.0, copied, false, false)
    }
}

impl Consumer {
    /// Copies from one reservation, retaining bytes when peeking.
    pub fn reserve_and_consume<F>(
        &mut self,
        limit: usize,
        peek: bool,
        copy_fn: F,
    ) -> Result<usize, TransportError>
    where
        F: for<'a> FnOnce(&mut VmReader<'a, Infallible>) -> Result<usize, (Error, usize)>,
    {
        if limit == 0 {
            return Ok(0);
        }
        let Some(mut reservation) = self.try_reserve(limit)? else {
            return Ok(0);
        };
        let copied = match reservation.consume_with(copy_fn) {
            Ok(n) | Err((_, n)) => n,
        };
        finish_copy(reservation.0, copied, peek, true)
    }
}

fn short_or_error(bytes: usize, error: TransportError) -> Result<usize, TransportError> {
    if bytes != 0 { Ok(bytes) } else { Err(error) }
}
