// SPDX-License-Identifier: MPL-2.0

//! Established full-duplex streams and directional pipe controls.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use typed_io::{
    abi,
    host::{Consumer, Mutex, PipeControl, Producer, pipe::Notifier},
};
use typed_io_protocols::vsock::{Address, AttemptId, Flow, ShutdownDirection};

use super::Connection;

/// Pipe controls named in the stored flow's orientation.
pub(super) struct FlowPipes {
    pub(super) initiator_to_acceptor: PipeControl,
    pub(super) acceptor_to_initiator: PipeControl,
}

impl FlowPipes {
    pub(super) fn initiator_roles(&self) -> ConnectedPipes {
        ConnectedPipes {
            tx: self.initiator_to_acceptor.clone(),
            rx: self.acceptor_to_initiator.clone(),
        }
    }
    pub(super) fn acceptor_roles(&self) -> ConnectedPipes {
        ConnectedPipes {
            tx: self.acceptor_to_initiator.clone(),
            rx: self.initiator_to_acceptor.clone(),
        }
    }
    pub(super) fn is_closed(&self) -> bool {
        self.initiator_to_acceptor.is_closed() && self.acceptor_to_initiator.is_closed()
    }
}
pub(super) struct ConnectedPipes {
    pub(super) tx: PipeControl,
    pub(super) rx: PipeControl,
}

impl ConnectedPipes {
    pub(super) fn close(&self, how: ShutdownDirection) {
        // A peer observing EOF must already get abi::EPIPE for its own writes.
        if matches!(how, ShutdownDirection::Receive | ShutdownDirection::Both) {
            self.rx.close_consumer();
        }
        if matches!(how, ShutdownDirection::Send | ShutdownDirection::Both) {
            self.tx.close_producer();
        }
    }
}

impl Connection {
    pub(super) fn matches(&self, flow: Flow, attempt: AttemptId) -> bool {
        self.attempt == attempt && self.flow.same_connection(flow)
    }
}

/// Host file's connected object; independent direction locks permit full duplex.
pub struct Connected {
    pub(super) local: Address,
    pub(super) peer: Address,
    pub(super) tx: Mutex<Producer>,
    pub(super) rx: Mutex<Consumer>,
    controls: ConnectedPipes,
    pub(super) polled: AtomicBool,
}

impl Connected {
    pub(super) fn new(
        local: Address,
        peer: Address,
        tx: Producer,
        rx: Consumer,
        controls: ConnectedPipes,
        notifier: Arc<dyn Notifier>,
    ) -> Result<Arc<Self>, i32> {
        tx.set_notifier(Some(notifier.clone()));
        rx.set_notifier(Some(notifier));
        Arc::try_new(Self {
            local,
            peer,
            tx: Mutex::new(tx)?,
            rx: Mutex::new(rx)?,
            controls,
            polled: AtomicBool::new(false),
        })
        .map_err(|_| abi::ENOMEM)
    }

    pub fn read(&self, user: u64, len: usize) -> Result<usize, i32> {
        if len == 0 {
            return Ok(0);
        }
        let mut rx = self.rx.lock();
        let ready = rx.readiness();
        if ready.flags & abi::READY_RESET == 0 && ready.flags & abi::READY_LOCAL_CLOSED != 0 {
            return Ok(0);
        }
        let Some(mut reservation) = rx.try_reserve(len)? else {
            return Ok(0);
        };
        let copied = reservation.consume_to_user(user, len);
        reservation.commit(copied)?;
        if copied == 0 {
            return Err(abi::EFAULT);
        }
        if copied < len && self.polled.load(Ordering::Relaxed) {
            // Short I/O is a not-ready observation for edge-triggered polling.
            // Requests use poll's threshold and report racing progress immediately.
            let _ = self.request(1, false);
        }
        Ok(copied)
    }

    pub fn write(&self, user: u64, len: usize) -> Result<usize, i32> {
        if len == 0 {
            return Ok(0);
        }
        let mut tx = self.tx.lock();
        let mut reservation = tx.try_reserve(len)?;
        let copied = reservation.produce_from_user(user, len);
        reservation.commit(copied)?;
        if copied == 0 {
            return Err(abi::EFAULT);
        }
        if copied < len && self.polled.load(Ordering::Relaxed) {
            let _ = self.request(1, true);
        }
        Ok(copied)
    }

    /// Requests one notification before a file task sleeps or returns `abi::EAGAIN`.
    pub fn request(&self, len: usize, write: bool) -> Result<(), i32> {
        if write {
            let capacity = self.controls.tx.producer_readiness().capacity as usize;
            self.controls
                .tx
                .request_producer(abi::producer_wake_threshold(len, capacity))
        } else {
            self.controls.rx.request_consumer(1)
        }
    }

    /// Samples readiness, requesting one future event only for an unready direction.
    /// A close racing the request has published a terminal event; the next sample
    /// observes its durable state even if the event has already been consumed.
    pub fn poll(&self) -> u32 {
        self.polled.store(true, Ordering::Relaxed);
        let tx = self.controls.tx.producer_readiness();
        let rx = self.controls.rx.consumer_readiness();
        let mut mask = 0;
        if rx.bytes != 0 || rx.flags != 0 {
            mask |= abi::POLLIN | abi::POLLRDNORM;
        } else {
            let _ = self.controls.rx.request_consumer(1);
        }
        if tx.bytes != 0 || tx.flags != 0 {
            mask |= abi::POLLOUT | abi::POLLWRNORM;
        } else {
            let _ = self.controls.tx.request_producer(1);
        }
        if rx.flags & (abi::READY_PEER_CLOSED | abi::READY_LOCAL_CLOSED) != 0 {
            mask |= abi::POLLRDHUP;
        }
        if (rx.flags | tx.flags) & abi::READY_RESET != 0 {
            mask |= abi::POLLERR | abi::POLLHUP;
        }
        if rx.flags & (abi::READY_PEER_CLOSED | abi::READY_LOCAL_CLOSED) != 0
            && tx.flags & (abi::READY_PEER_CLOSED | abi::READY_LOCAL_CLOSED) != 0
        {
            mask |= abi::POLLHUP;
        }
        mask
    }
    pub(super) fn shutdown(&self, how: ShutdownDirection) {
        self.controls.close(how);
    }

    pub fn reset(&self) {
        self.controls.tx.reset();
        self.controls.rx.reset();
    }
}
