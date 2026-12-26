// SPDX-License-Identifier: MPL-2.0

//! Established TypedIO vsock connections.
//! Connected owns the byte-pipe roles used by VsockStreamSocket.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use ostd::irq::IrqLine;
use typed_io::{
    Consumer, PipeObserver, Producer, TransportError, abi,
    abi::{
        VSOCK_SPIN_DEFAULT_US as SPIN_LIMIT_US, VSOCK_SPIN_INITIAL_US as SPIN_INITIAL_US,
        VSOCK_SPIN_STEP_US as SPIN_STEP_US,
    },
};

use super::*;
use crate::{
    process::signal::Poller,
    time::{Clock, clocks::MonotonicClock},
};
static VSOCK_SPIN: AtomicU32 = AtomicU32::new(1);
aster_cmdline::define_kv_param!("typedio_vsock_spin", VSOCK_SPIN);

pub(super) enum Direction {
    Send { remaining_bytes: usize },
    Receive,
}

pub(super) struct Connected {
    // Drop roles (and stop host publication) before unregistering callbacks.
    tx: Mutex<Producer>,
    rx: Mutex<Consumer>,
    tx_observer: PipeObserver,
    rx_observer: PipeObserver,
    _irq: IrqLine,
    pollee: Pollee,
    polled: Arc<AtomicBool>,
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
        polled: Arc<AtomicBool>,
        peer: VsockSocketAddr,
        driver: Arc<Driver>,
        control: VsockControlMessage,
    ) -> Result<Arc<Self>> {
        let mut line =
            IrqLine::alloc().map_err(|_| errno!(ENOBUFS, "no vsock IRQ line available"))?;
        let tx_observer = tx.observer();
        let rx_observer = rx.observer();
        let tx_irq_observer = tx_observer.clone();
        let rx_irq_observer = rx_observer.clone();
        let irq_pollee = pollee.clone();
        line.on_active(move |_| {
            // Taking and arming is atomic and never changes a task's demand.
            // With no request, only terminal transitions can raise the line.
            let tx_pending = tx_irq_observer.take_events_rearm();
            let rx_pending = rx_irq_observer.take_events_rearm();
            let mut events = IoEvents::empty();
            if tx_pending != 0 {
                events |= IoEvents::OUT;
            }
            if rx_pending != 0 {
                events |= IoEvents::IN;
            }
            if (tx_pending | rx_pending)
                & (abi::PIPE_PEER_CLOSED | abi::PIPE_LOCAL_CLOSED | abi::PIPE_RESET)
                != 0
            {
                events |= IoEvents::HUP | IoEvents::RDHUP | IoEvents::ERR;
            }
            if !events.is_empty() {
                irq_pollee.notify(events);
            }
        });
        tx.bind_irq(&line).map_err(pipe_error)?;
        rx.bind_irq(&line).map_err(pipe_error)?;
        let tx_capacity = tx.readiness().capacity as usize;
        let spin_limit_us = if VSOCK_SPIN.load(Ordering::Relaxed) == 0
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
            tx_observer,
            rx_observer,
            _irq: line,
            pollee,
            polled,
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
        if (self.tx_observer.readiness().flags | self.rx_observer.readiness().flags)
            & abi::READY_RESET
            != 0
            && !self.reported_reset.swap(true, Ordering::Relaxed)
        {
            Some(Errno::ECONNRESET)
        } else {
            None
        }
    }
    pub(super) fn events(&self) -> IoEvents {
        let tx_ready = self.tx_observer.readiness();
        let rx_ready = self.rx_observer.readiness();
        // An unready direction needs one host notification for later pollers.
        // A concurrent close can reject the request; its terminal event already
        // wakes pollers, and the next readiness sample reports the closed role.
        let mut events = IoEvents::empty();
        if rx_ready.bytes != 0 || rx_ready.flags != 0 {
            events |= IoEvents::IN;
        } else {
            let _ = self.rx_observer.request(abi::PIPE_DATA_AVAILABLE, 1);
        }
        if tx_ready.bytes != 0 || tx_ready.flags != 0 {
            events |= IoEvents::OUT;
        } else {
            let _ = self.tx_observer.request(abi::PIPE_SPACE_AVAILABLE, 1);
        }
        if rx_ready.flags & (abi::READY_PEER_CLOSED | abi::READY_LOCAL_CLOSED) != 0 {
            events |= IoEvents::RDHUP;
        }
        if tx_ready.flags & (abi::READY_PEER_CLOSED | abi::READY_LOCAL_CLOSED) != 0
            && rx_ready.flags & (abi::READY_PEER_CLOSED | abi::READY_LOCAL_CLOSED) != 0
        {
            events |= IoEvents::HUP;
        }
        if (rx_ready.flags | tx_ready.flags) & abi::READY_RESET != 0 {
            events |= IoEvents::ERR | IoEvents::HUP;
        }
        events
    }

    /// Retries an I/O operation until it succeeds or fails other than EAGAIN.
    ///
    /// Blocking calls spin briefly, then request one notification and wait.
    /// Nonblocking calls request a notification and return EAGAIN.
    /// A sender requests at most half the ring capacity or its remaining bytes.
    pub(super) fn wait_io(
        &self,
        direction: Direction,
        nonblocking: bool,
        timeout: Option<Duration>,
        mut attempt: impl FnMut() -> Result<usize>,
    ) -> Result<usize> {
        let (observer, cause, events, threshold, index) = match direction {
            Direction::Send { remaining_bytes } => (
                &self.tx_observer,
                abi::PIPE_SPACE_AVAILABLE,
                IoEvents::OUT,
                abi::producer_wake_threshold(remaining_bytes, self.tx_capacity),
                0,
            ),
            Direction::Receive => (
                &self.rx_observer,
                abi::PIPE_DATA_AVAILABLE,
                IoEvents::IN,
                1,
                1,
            ),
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
            let may_spin = !nonblocking && window != 0 && !timeout.is_some_and(|t| t.is_zero());
            if may_spin && let Some(result) = self.spin_retry(index, window, &mut attempt) {
                return result;
            }
            if !nonblocking && poller.is_none() {
                let mut p = Poller::new(timeout.as_ref());
                // Register before requesting, including immediate host publication.
                self.pollee.register_poller(p.as_handle_mut(), events);
                poller = Some(p);
            }
            // Failure may precede registration by an arbitrary interval. The
            // host samples readiness under its publication lock and delivers an
            // immediate event if the peer has already satisfied the request.
            match observer.request(cause, threshold) {
                Ok(()) => (),
                // Recheck through the direction-specific operation: SHUT_RD
                // means EOF, whereas a closed sending role means EPIPE.
                Err(TransportError(abi::EPIPE)) => return attempt(),
                Err(error) => return Err(pipe_error(error)),
            }
            if nonblocking {
                return Err(errno!(EAGAIN, "vsock pipe is not ready"));
            }
            let start = MonotonicClock::get().read_time();
            poller
                .as_ref()
                .unwrap()
                .wait()
                .map_err(|error| crate::net::socket::map_socket_wait_error(error, timeout))?;
            // Quick wakes revive a window that unsuccessful spinning reduced to
            // zero. Slow peers continue to sleep without burning a whole window.
            if MonotonicClock::get().read_time() - start
                < Duration::from_micros(self.spin_limit_us as u64)
            {
                let old = self.spin_us[index].load(Ordering::Relaxed);
                self.grow_spin_window(index, old);
            }
        }
    }

    fn grow_spin_window(&self, index: usize, from_us: u32) {
        self.spin_us[index].store(
            (from_us + SPIN_STEP_US).min(self.spin_limit_us),
            Ordering::Relaxed,
        );
    }

    fn spin_retry(
        &self,
        index: usize,
        window_us: u32,
        attempt_fn: &mut impl FnMut() -> Result<usize>,
    ) -> Option<Result<usize>> {
        let start = MonotonicClock::get().read_time();
        while MonotonicClock::get().read_time() - start < Duration::from_micros(window_us as u64) {
            // Honor the local scheduler without locking every CPU's run queue.
            ostd::task::scheduler::might_preempt();
            core::hint::spin_loop();
            match attempt_fn() {
                Err(error) if error.error() == Errno::EAGAIN => (),
                result => {
                    self.grow_spin_window(index, window_us);
                    return Some(result);
                }
            }
        }
        self.spin_us[index].store(window_us / 2, Ordering::Relaxed);
        None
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
            let result = if let Some(mut view) = reader.as_contiguous() {
                let result = tx.produce(&mut view);
                drop(view);
                if let Ok(bytes) = result {
                    reader.skip_some(bytes);
                }
                result
            } else {
                tx.reserve_and_produce(reader.sum_lens(), |dst| reader.read(dst))
            };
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
        if !reader.is_empty() && self.polled.load(Ordering::Relaxed) {
            // A short write lets edge-triggered callers stop without EAGAIN.
            // Request poll's threshold; racing peer progress reports immediately.
            let _ = self.tx_observer.request(abi::PIPE_SPACE_AVAILABLE, 1);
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
            let result = if let Some(mut view) = writer.as_contiguous() {
                let result = rx.consume(&mut view, peek);
                drop(view);
                if let Ok(bytes) = result {
                    writer.skip_some(bytes);
                }
                result
            } else {
                rx.reserve_and_consume(writer.sum_lens(), peek, |src| writer.write(src))
            };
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
        if total != 0 && !writer.is_empty() && self.polled.load(Ordering::Relaxed) {
            // A peek leaves the current bytes queued. Only new data should
            // produce another edge for an edge-triggered poller.
            let threshold = if peek {
                self.rx_observer.readiness().bytes as usize + 1
            } else {
                1
            };
            let _ = self
                .rx_observer
                .request(abi::PIPE_DATA_AVAILABLE, threshold);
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
        self.driver.queue_control(self.control);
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
