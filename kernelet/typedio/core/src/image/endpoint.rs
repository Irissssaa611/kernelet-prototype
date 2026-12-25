// SPDX-License-Identifier: MPL-2.0
//! Move-only pipe roles and bounded views of retained host storage.
use alloc::sync::Arc;

use ostd::{
    Error,
    irq::IrqLine,
    mm::{FallibleVmRead, FallibleVmWrite, Infallible, VmReader, VmWriter},
    sync::{LocalIrqDisabled, SpinLock},
};

use super::{TransportError, service};
use crate::{DecodeCx, EncodeCx, Message, TransferError, abi};

struct Route {
    closed: bool,
    binding: Option<IrqLine>,
}
struct Endpoint {
    id: u64,
    route: SpinLock<Route, LocalIrqDisabled>,
}
impl Endpoint {
    fn call(&self, op: u64, args: [u64; 3]) -> Result<u64, TransportError> {
        let route = self.route.lock();
        if route.closed {
            return Err(TransportError(abi::EPIPE));
        }
        service(op, [self.id, args[0], args[1], args[2]])
    }
    fn close(&self) -> Result<(), TransportError> {
        let mut route = self.route.lock();
        if route.closed {
            return Ok(());
        }
        // A forgotten reservation keeps the host role alive until instance teardown.
        // In particular, never invalidate its mapping by force.
        service(abi::PIPE_CLOSE, [self.id, 0, 0, 0])?;
        route.closed = true;
        route.binding = None;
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
        if self
            .0
            .call(abi::PIPE_READINESS, [&mut out as *mut _ as u64, 0, 0])
            .is_err()
        {
            out.flags = 4;
        }
        out
    }
    pub fn take_events(&self) -> u32 {
        self.0.call(abi::TAKE_EVENTS, [0; 3]).unwrap_or(0) as u32
    }
    pub fn take_events_rearm(&self) -> u32 {
        self.0.call(abi::TAKE_EVENTS, [1, 0, 0]).unwrap_or(0) as u32
    }
    /// Requests one event and arms delivery; concurrent requests use the minimum.
    pub fn request(&self, mask: u32, threshold: usize) -> Result<(), TransportError> {
        self.0
            .call(abi::PIPE_SET_INTEREST, [mask as u64, threshold as u64, 0])
            .map(|_| ())
    }
    pub fn rearm_irq(&self) -> bool {
        self.0.call(abi::REARM, [0; 3]).unwrap_or(1) != 0
    }
    pub fn set_interest(&self, mask: u32) -> Result<(), TransportError> {
        self.0
            .call(
                abi::PIPE_SET_INTEREST,
                [mask as u64, u64::from(mask != 0), 0],
            )
            .map(|_| ())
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
                let mut route = self.inner().route.lock();
                if route.closed {
                    return Err(TransportError(abi::EPIPE));
                }
                service(abi::BIND_IRQ, [self.inner().id, line.num() as u64, 0, 0])?;
                route.binding = Some(line.clone());
                Ok(())
            }
            pub fn set_interest(&self, mask: u32) -> Result<(), TransportError> {
                self.observer().set_interest(mask)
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
                    let mut route = self.inner().route.lock();
                    // A forgotten claim may keep storage alive, but it must not
                    // keep publishing interrupts after this image role is gone.
                    let _ = service(abi::BIND_IRQ, [self.inner().id, abi::UNBOUND, 0, 0]);
                    route.closed = true;
                    route.binding = None;
                }
            }
        }
        // SAFETY: The host validates endpoint ownership on every operation. The
        // padding-free wire and digest are identical on both sides. Views are only
        // constructed after a successful host reservation, never from wire bytes.
        unsafe impl Message for $name {
            type Wire = [u8; 8];
            const DIGEST: u64 = abi::endpoint_digest($producer);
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
                    let _ = service(abi::PIPE_CLOSE, [id, 0, 0, 0]);
                    return Ok(Self(None));
                }
                Ok(Self(Some(Arc::new(Endpoint {
                    id,
                    route: SpinLock::new(Route {
                        closed: false,
                        binding: None,
                    }),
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
        let present = endpoint.call(
            abi::PIPE_RESERVE,
            [limit as u64, &mut record as *mut _ as u64, 0],
        )?;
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
        // range. The higher-ranked callback cannot retain the view past the call.
        let mut view = unsafe {
            VmWriter::from_kernel_space((r.record.address as usize + r.progress) as *mut u8, len)
        };
        let result = transfer(&mut view);
        // Use actual cursor progress, not a caller's potentially incorrect count.
        r.progress += len - view.avail();
        match result {
            Ok(_) => Ok(len - view.avail()),
            Err((error, _)) => Err((error, len - view.avail())),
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
        // reuse until commit/cancel. The callback cannot retain its bounded view.
        let mut view = unsafe {
            VmReader::from_kernel_space((r.record.address as usize + r.progress) as *const u8, len)
        };
        let result = transfer(&mut view);
        r.progress += len - view.remain();
        match result {
            Ok(_) => Ok(len - view.remain()),
            Err((error, _)) => Err((error, len - view.remain())),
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

fn copy_tenant(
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
        if let Err(error) = endpoint.call(abi::PIPE_COPY, [&mut out as *mut _ as u64, 0, 0]) {
            return if total != 0 { Ok(total) } else { Err(error) };
        }
        if out.status != 0 && (flags & 1 != 0 || out.bytes == 0) {
            return if total != 0 {
                Ok(total)
            } else {
                Err(TransportError(out.status))
            };
        }
        total += out.bytes as usize;
        // The copy stopped at the end of the pipe's contiguous bytes or space,
        // or at the end of the user range. A peek releases no bytes, so a
        // second call would copy the same bytes again.
        if out.fault == u64::MAX || total == len || (flags & 2 != 0 && total != 0) {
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
            return if total != 0 {
                Ok(total)
            } else {
                Err(TransportError(abi::EFAULT))
            };
        }
    }
}
impl Producer {
    /// Copies one contiguous user-memory prefix with a single host call.
    pub fn produce(&mut self, src: &mut VmReader) -> Result<usize, TransportError> {
        if src.remain() == 0 {
            return Ok(0);
        }
        if src.cursor().addr() >= ostd::mm::KERNEL_VADDR_RANGE.start {
            let mut r = self.try_reserve(src.remain())?;
            let n = match r.produce(src) {
                Ok(n) | Err((_, n)) => n,
            };
            r.commit(n)?;
            return if n == 0 {
                Err(TransportError(abi::EFAULT))
            } else {
                Ok(n)
            };
        }
        let n = copy_tenant(self.inner(), src.cursor().addr(), src.remain(), 1)?;
        src.skip(n);
        Ok(n)
    }
}
impl Consumer {
    /// Copies one contiguous user-memory prefix; a peek releases no bytes.
    pub fn consume(&mut self, dst: &mut VmWriter, peek: bool) -> Result<usize, TransportError> {
        if dst.avail() == 0 {
            return Ok(0);
        }
        if dst.cursor().addr() >= ostd::mm::KERNEL_VADDR_RANGE.start {
            let Some(mut r) = self.try_reserve(dst.avail())? else {
                return Ok(0);
            };
            let n = match r.consume(dst) {
                Ok(n) | Err((_, n)) => n,
            };
            r.commit(if peek { 0 } else { n })?;
            return if n == 0 {
                Err(TransportError(abi::EFAULT))
            } else {
                Ok(n)
            };
        }
        let n = copy_tenant(
            self.inner(),
            dst.cursor().addr(),
            dst.avail(),
            if peek { 2 } else { 0 },
        )?;
        dst.skip(n);
        Ok(n)
    }
}
