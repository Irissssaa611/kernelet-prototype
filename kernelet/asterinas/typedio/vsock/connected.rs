// SPDX-License-Identifier: MPL-2.0
//! Independent direction locks; IRQ callbacks only touch metadata and the pollee.
use core::sync::atomic::{AtomicBool, Ordering};

use ostd::irq::IrqLine;
use typed_io::{Consumer, PipeObserver, Producer, TransportError, abi};

use super::*;

pub(super) struct Connected {
    // Drop roles (and stop host publication) before unregistering callbacks.
    tx: Mutex<Producer>,
    rx: Mutex<Consumer>,
    tx_events: PipeObserver,
    rx_events: PipeObserver,
    _irq: IrqLine,
    pollee: Pollee,
    reported_reset: AtomicBool,
    driver: Arc<Driver>,
    control: VsockControlMessage,
    pub(super) peer: VsockSocketAddr,
}
impl Connected {
    pub(super) fn new(
        tx: Producer,
        rx: Consumer,
        pollee: Pollee,
        peer: VsockSocketAddr,
        driver: Arc<Driver>,
        control: VsockControlMessage,
    ) -> Result<Arc<Self>> {
        let mut line =
            IrqLine::alloc().map_err(|_| errno!(ENOBUFS, "no vsock IRQ line available"))?;
        let tx_events = tx.observer();
        let rx_events = rx.observer();
        let tx_irq = tx_events.clone();
        let rx_irq = rx_events.clone();
        let irq_pollee = pollee.clone();
        let retry = line.clone();
        line.on_active(move |_| {
            // One bounded drain/rearm pass. Pending work is rescheduled on the
            // line, never spun on in interrupt context. No socket/direction locks.
            let tx = tx_irq.take_events();
            let rx = rx_irq.take_events();
            let mut events = IoEvents::empty();
            if tx != 0 {
                events |= IoEvents::OUT;
            }
            if rx != 0 {
                events |= IoEvents::IN;
            }
            if (tx | rx) & (abi::PIPE_PEER_CLOSED | abi::PIPE_LOCAL_CLOSED | abi::PIPE_RESET) != 0 {
                events |= IoEvents::HUP | IoEvents::RDHUP | IoEvents::ERR;
            }
            if !events.is_empty() {
                irq_pollee.notify(events);
            }
            let tx_armed = tx_irq.rearm_irq();
            let rx_armed = rx_irq.rearm_irq();
            if !tx_armed || !rx_armed {
                retry.raise();
            }
        });
        tx.bind_irq(&line).map_err(pipe_error)?;
        rx.bind_irq(&line).map_err(pipe_error)?;
        // Pollee has no subscription-count API. Ordinary interest remains enabled;
        // notify only visits registered observers, never unrelated socket tasks.
        tx.set_interest(abi::PIPE_SPACE_AVAILABLE)
            .map_err(pipe_error)?;
        rx.set_interest(abi::PIPE_DATA_AVAILABLE)
            .map_err(pipe_error)?;
        line.raise();
        Ok(Arc::new(Self {
            tx: Mutex::new(tx),
            rx: Mutex::new(rx),
            tx_events,
            rx_events,
            _irq: line,
            pollee,
            reported_reset: AtomicBool::new(false),
            driver,
            control,
            peer,
        }))
    }
    pub(super) fn take_error(&self) -> Option<Errno> {
        if (self.tx_events.readiness().flags | self.rx_events.readiness().flags) & 2 != 0
            && !self.reported_reset.swap(true, Ordering::Relaxed)
        {
            Some(Errno::ECONNRESET)
        } else {
            None
        }
    }
    pub(super) fn events(&self) -> IoEvents {
        let tx = self.tx_events.readiness();
        let rx = self.rx_events.readiness();
        let mut events = IoEvents::empty();
        if rx.bytes != 0 || rx.flags != 0 {
            events |= IoEvents::IN;
        }
        if tx.bytes != 0 || tx.flags != 0 {
            events |= IoEvents::OUT;
        }
        if rx.flags & 5 != 0 {
            events |= IoEvents::RDHUP;
        }
        if tx.flags & 5 != 0 && rx.flags & 5 != 0 {
            events |= IoEvents::HUP;
        }
        if (rx.flags | tx.flags) & 2 != 0 {
            events |= IoEvents::ERR | IoEvents::HUP;
        }
        events
    }
    pub(super) fn send(&self, reader: &mut dyn MultiRead) -> Result<usize> {
        if reader.is_empty() {
            return Ok(0);
        }
        let mut tx = self.tx.lock();
        let mut total = 0;
        // At most two contiguous claims cover one entire ring. Return available
        // progress rather than sleeping for the remainder of a large write.
        for _ in 0..2 {
            match reader.read_pipe(&mut tx) {
                Ok(n) => total += n,
                Err(_) if total != 0 => break,
                Err(e) => return Err(pipe_error(e)),
            }
            self.pollee.invalidate();
            if reader.is_empty() {
                break;
            }
        }
        Ok(total)
    }
    pub(super) fn recv(&self, writer: &mut dyn MultiWrite, peek: bool) -> Result<usize> {
        if writer.is_empty() {
            return Ok(0);
        }
        let mut rx = self.rx.lock();
        let mut total = 0;
        for _ in 0..2 {
            match writer.write_pipe(&mut rx, peek) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(TransportError(abi::EPIPE)) => break,
                Err(_) if total != 0 => break,
                Err(e) => return Err(pipe_error(e)),
            }
            self.pollee.invalidate();
            if peek || writer.is_empty() {
                break;
            }
        }
        Ok(total)
    }
    pub(super) fn shutdown(&self, cmd: SockShutdownCmd) -> Result<()> {
        // Never hold both direction locks, or the socket state lock, while copying.
        // Close the receiving role first. A peer that then reads end-of-file
        // from the sending role already gets EPIPE for its own writes.
        if cmd.shut_read() {
            self.rx.lock().close().map_err(pipe_error)?;
        }
        if cmd.shut_write() {
            self.tx.lock().close().map_err(pipe_error)?;
        }
        self.pollee
            .notify(IoEvents::IN | IoEvents::OUT | IoEvents::RDHUP | IoEvents::HUP);
        Ok(())
    }
}
impl Drop for Connected {
    fn drop(&mut self) {
        // Closing roles first preserves already-published transmit data. The
        // control message lets the router reap a flow whose last peer just closed.
        // The receiving role goes first, as in `shutdown`.
        let _ = self.rx.lock().close();
        let _ = self.tx.lock().close();
        self.driver.command(self.control);
    }
}
#[track_caller]
fn pipe_error(error: TransportError) -> Error {
    match error.0 {
        abi::EAGAIN | abi::EBUSY => errno!(EAGAIN, "vsock pipe is not ready"),
        abi::EFAULT => errno!(EFAULT, "vsock user buffer fault"),
        abi::EPIPE => errno!(EPIPE, "vsock pipe is closed"),
        abi::ECONNRESET => errno!(ECONNRESET, "vsock peer reset the connection"),
        _ => errno!(EIO, "vsock pipe service failed"),
    }
}
