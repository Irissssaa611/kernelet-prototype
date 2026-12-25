// SPDX-License-Identifier: MPL-2.0
//! Independent direction locks; IRQ callbacks only touch metadata and the pollee.
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ostd::irq::IrqLine;
use typed_io::{Consumer, PipeObserver, Producer, TransportError, abi};

use super::*;
use crate::{
    process::signal::Poller,
    time::{Clock, clocks::MonotonicClock},
};

/// Maximum retry time before parking a task. Zero disables spinning.
const SPIN_LIMIT_US: u32 = 20;
const SPIN_INITIAL_US: u32 = 4;

pub(super) struct Connected {
    // Drop roles (and stop host publication) before unregistering callbacks.
    tx: Mutex<Producer>,
    rx: Mutex<Consumer>,
    tx_events: PipeObserver,
    rx_events: PipeObserver,
    _irq: IrqLine,
    pollee: Pollee,
    reported_reset: AtomicBool,
    tx_capacity: usize,
    spin_limit_us: u32,
    // Advisory only: concurrent callers may overwrite each other's estimate.
    spin_us: [AtomicU32; 2],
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
        line.on_active(move |_| {
            // Taking and arming is atomic and never changes a task's demand.
            // With no request, only terminal transitions can raise the line.
            let tx = tx_irq.take_events_rearm();
            let rx = rx_irq.take_events_rearm();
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
        });
        tx.bind_irq(&line).map_err(pipe_error)?;
        rx.bind_irq(&line).map_err(pipe_error)?;
        let tx_capacity = tx.readiness().capacity as usize;
        let spin_limit_us = if ostd::boot::boot_info()
            .kernel_cmdline
            .split_whitespace()
            .any(|p| p == "typedio_vsock_spin=0")
            || (peer.cid == driver.cid() && ostd::cpu::num_cpus() == 1)
        {
            0
        } else {
            SPIN_LIMIT_US
        };
        line.raise();
        Ok(Arc::new(Self {
            tx: Mutex::new(tx),
            rx: Mutex::new(rx),
            tx_events,
            rx_events,
            _irq: line,
            pollee,
            reported_reset: AtomicBool::new(false),
            tx_capacity,
            spin_limit_us,
            spin_us: [const { AtomicU32::new(SPIN_INITIAL_US) }; 2],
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
        } else {
            let _ = self.rx_events.request(abi::PIPE_DATA_AVAILABLE, 1);
        }
        if tx.bytes != 0 || tx.flags != 0 {
            events |= IoEvents::OUT;
        } else {
            let _ = self.tx_events.request(abi::PIPE_SPACE_AVAILABLE, 1);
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
    /// Registers before requesting, so even immediate publication wakes the waiter.
    /// Unlike poll, a blocked writer retains its byte threshold. Multiple callers
    /// share minimum demand in the host and all matching pollee observers wake.
    pub(super) fn wait_io(
        &self,
        sending: bool,
        nonblocking: bool,
        timeout: Option<Duration>,
        bytes: usize,
        mut attempt: impl FnMut() -> Result<usize>,
    ) -> Result<usize> {
        let (observer, cause, events, threshold, index) = if sending {
            (
                &self.tx_events,
                abi::PIPE_SPACE_AVAILABLE,
                IoEvents::OUT,
                bytes.min(self.tx_capacity / 2).max(1),
                0,
            )
        } else {
            (
                &self.rx_events,
                abi::PIPE_DATA_AVAILABLE,
                IoEvents::IN,
                1,
                1,
            )
        };
        let mut poller = None;
        loop {
            match attempt() {
                Err(e) if e.error() == Errno::EAGAIN => (),
                result => return result,
            }
            let window = self.spin_us[index]
                .load(Ordering::Relaxed)
                .min(self.spin_limit_us);
            if !nonblocking
                && window != 0
                && !timeout.is_some_and(|t| t.is_zero())
                && crate::sched::nr_queued_and_running().0 == 0
            {
                let start = MonotonicClock::get().read_time();
                while MonotonicClock::get().read_time() - start
                    < Duration::from_micros(window as u64)
                {
                    // No direction lock spans retries; honor pending scheduling work.
                    ostd::task::scheduler::might_preempt();
                    core::hint::spin_loop();
                    match attempt() {
                        Err(e) if e.error() == Errno::EAGAIN => (),
                        result => {
                            self.spin_us[index]
                                .store((window + 2).min(self.spin_limit_us), Ordering::Relaxed);
                            return result;
                        }
                    }
                }
                self.spin_us[index].store(window / 2, Ordering::Relaxed);
            }
            if !nonblocking && poller.is_none() {
                let mut p = Poller::new(timeout.as_ref());
                self.pollee.register_poller(p.as_handle_mut(), events);
                poller = Some(p);
            }
            // Failure may precede registration by an arbitrary interval. The
            // host samples readiness under its publication lock and delivers an
            // immediate event if the peer has already satisfied the request.
            observer.request(cause, threshold).map_err(pipe_error)?;
            if nonblocking {
                return Err(errno!(EAGAIN, "vsock pipe is not ready"));
            }
            let start = MonotonicClock::get().read_time();
            poller
                .as_ref()
                .unwrap()
                .wait()
                .map_err(|err| match err.error() {
                    Errno::ERESTARTSYS if timeout.is_some() => {
                        errno!(EINTR, "the socket operation is interrupted by a signal")
                    }
                    Errno::ETIME => errno!(EAGAIN, "the socket timeout expired"),
                    _ => err,
                })?;
            // Quick wakes revive a window that unsuccessful spinning reduced to
            // zero. Slow peers continue to sleep without burning a whole window.
            if MonotonicClock::get().read_time() - start
                < Duration::from_micros(self.spin_limit_us as u64)
            {
                let old = self.spin_us[index].load(Ordering::Relaxed);
                self.spin_us[index].store((old + 2).min(self.spin_limit_us), Ordering::Relaxed);
            }
        }
    }
    pub(super) fn send(&self, reader: &mut dyn MultiRead, polled: &AtomicBool) -> Result<usize> {
        if reader.is_empty() {
            return Ok(0);
        }
        let mut tx = self.tx.lock();
        let mut total = 0;
        // At most two contiguous claims cover one entire ring. Return available
        // progress rather than sleeping for the remainder of a large write.
        for _ in 0..2 {
            let result = reader.read_pipe(&mut tx);
            self.pollee.invalidate();
            match result {
                Ok(n) => total += n,
                Err(_) if total != 0 => break,
                Err(e) => return Err(pipe_error(e)),
            }
            if reader.is_empty() {
                break;
            }
        }
        if !reader.is_empty() && polled.load(Ordering::Relaxed) {
            // A short write lets edge-triggered callers stop without EAGAIN.
            // Request poll's threshold; racing peer progress reports immediately.
            let _ = self.tx_events.request(abi::PIPE_SPACE_AVAILABLE, 1);
        }
        Ok(total)
    }
    pub(super) fn recv(
        &self,
        writer: &mut dyn MultiWrite,
        peek: bool,
        polled: &AtomicBool,
    ) -> Result<usize> {
        if writer.is_empty() {
            return Ok(0);
        }
        let mut rx = self.rx.lock();
        let mut total = 0;
        for _ in 0..2 {
            let result = writer.write_pipe(&mut rx, peek);
            self.pollee.invalidate();
            match result {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(TransportError(abi::EPIPE)) => break,
                Err(_) if total != 0 => break,
                Err(e) => return Err(pipe_error(e)),
            }
            if peek || writer.is_empty() {
                break;
            }
        }
        if total != 0 && !writer.is_empty() && polled.load(Ordering::Relaxed) {
            let _ = self.rx_events.request(abi::PIPE_DATA_AVAILABLE, 1);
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
