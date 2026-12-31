// SPDX-License-Identifier: MPL-2.0

//! The TypedIO vsock control driver.
//! Driver manages handshakes and control messages for VsockStreamSocket.

use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, Ordering};

use ostd::{irq::IrqLine, sync::WaitQueue, task::Task};
use spin::Once;
use typed_io::{Queue, QueueOptions, RequestTag, TransferError};

use super::*;
use crate::{
    thread::kernel_thread::ThreadOptions,
    time::{
        Clock,
        clocks::MonotonicClock,
        timer::{Timeout, TimerGuard},
    },
};

/// Receive and transmit request credits per control queue.
const DEPTH: usize = 32;
/// Bounded control backlog, including replies and resets for admitted flows.
const COMMAND_LIMIT: usize = 1024;
// Match the native vsock transport and Linux default connection timeout.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
static DRIVER: Once<Arc<Driver>> = Once::new();

pub(super) struct WorkerWakeup {
    pending: AtomicBool,
    wait: WaitQueue,
}

impl WorkerWakeup {
    pub(super) fn notify(&self) {
        self.pending.store(true, Ordering::Release);
        self.wait.wake_one();
    }
}
pub(super) struct Binding {
    pub(super) port: u32,
}

struct Attempt {
    message: VsockControlMessage,
    socket: Weak<Core>,
    listener: Option<Weak<Core>>,
    deadline: Duration,
}

struct Registry {
    ports: BTreeMap<u32, Weak<Binding>>,
    listeners: BTreeMap<u32, Weak<Core>>,
    attempts: Vec<Attempt>,
    commands: VecDeque<VsockControlMessage>,
    next_port: u32,
    next_attempt: u32,
}
pub(super) struct Driver {
    config: VsockConfig,
    registry: Mutex<Registry>,
    signal: Arc<WorkerWakeup>,
}
pub(super) fn driver() -> Option<&'static Arc<Driver>> {
    DRIVER.get()
}
pub(crate) fn init() {
    let Some(device) = typed_io::discover::<VsockProtocol>()
        .expect("TypedIO vsock discovery")
        .into_iter()
        .next()
    else {
        return;
    };
    let config = *device.config();
    assert!(
        config.cid >= typed_io::abi::VSOCK_FIRST_GUEST_CID
            && config.cid != typed_io::abi::VSOCK_CID_ANY,
        "TypedIO vsock: invalid guest CID"
    );
    assert!(
        config.attempt_epoch != 0,
        "TypedIO vsock: zero attempt epoch"
    );
    assert!(
        config.max_flows > 0 && config.max_flows <= typed_io::abi::VSOCK_DEFAULT_MAX_FLOWS,
        "TypedIO vsock: too many flows"
    );
    assert!(
        config.max_control_queues == VSOCK_CONTROL_QUEUES,
        "TypedIO vsock: two control queues required"
    );
    assert!(
        config.max_control_queue_depth >= DEPTH as u32,
        "TypedIO vsock: insufficient control depth"
    );
    let options = QueueOptions {
        depth: DEPTH as u32,
        buffer_slots: 0,
        max_buffer_pages: 1,
    };
    let rx = device
        .open_queue(options)
        .expect("TypedIO vsock event queue");
    let tx = device
        .open_queue(options)
        .expect("TypedIO vsock control queue");
    let driver = Arc::new(Driver {
        config,
        registry: Mutex::new(Registry {
            ports: BTreeMap::new(),
            listeners: BTreeMap::new(),
            attempts: Vec::with_capacity(config.max_flows as usize),
            commands: VecDeque::with_capacity(COMMAND_LIMIT),
            next_port: EPHEMERAL_PORT_START,
            next_attempt: 1,
        }),
        signal: Arc::new(WorkerWakeup {
            pending: AtomicBool::new(true),
            wait: WaitQueue::new(),
        }),
    });
    let mut line = IrqLine::alloc().expect("TypedIO vsock control IRQ");
    let signal = driver.signal.clone();
    line.on_active(move |_| signal.notify());
    rx.bind_irq(&line).expect("TypedIO vsock receive IRQ bind");
    tx.bind_irq(&line).expect("TypedIO vsock transmit IRQ bind");
    DRIVER.call_once(|| driver.clone());
    ostd::info!(
        "TypedIO vsock: cid={} epoch={} capacity={}",
        config.cid,
        config.attempt_epoch,
        config.pipe_capacity
    );
    ThreadOptions::new(move || run(driver, rx, tx, line)).spawn();
}

impl Driver {
    pub(super) fn wake_worker(&self) {
        self.signal.notify();
    }
    pub(super) fn pipe_capacity(&self) -> u32 {
        self.config.pipe_capacity
    }

    pub(super) fn cid(&self) -> u32 {
        self.config.cid
    }
    pub(super) fn max_flows(&self) -> usize {
        self.config.max_flows as usize
    }
    pub(super) fn bind(&self, requested: u32) -> Result<Arc<Binding>> {
        let mut registry = self.registry.lock();
        registry
            .ports
            .retain(|_, binding| binding.strong_count() != 0);
        if registry.ports.len() >= self.max_flows() {
            return Err(errno!(ENOBUFS, "too many vsock bindings"));
        }
        let port = if requested == VMADDR_PORT_ANY || requested == 0 {
            loop {
                let port = registry.next_port;
                registry.next_port = if port == VMADDR_PORT_ANY - 1 {
                    EPHEMERAL_PORT_START
                } else {
                    port + 1
                };
                if !registry.ports.contains_key(&port) {
                    break port;
                }
            }
        } else {
            requested
        };
        if registry.ports.contains_key(&port) {
            return Err(errno!(EADDRINUSE, "vsock port is in use"));
        }
        let binding = Arc::new(Binding { port });
        registry.ports.insert(port, Arc::downgrade(&binding));
        Ok(binding)
    }
    pub(super) fn listen(&self, port: u32, socket: &Arc<Core>) {
        self.registry
            .lock()
            .listeners
            .insert(port, Arc::downgrade(socket));
    }
    pub(super) fn connect(&self, socket: &Arc<Core>, flow: Flow) -> Result<()> {
        let mut registry = self.registry.lock();
        if registry.attempts.len() >= self.max_flows() || registry.commands.len() == COMMAND_LIMIT {
            return Err(errno!(ENOBUFS, "vsock connection admission exhausted"));
        }
        let sequence = registry.next_attempt;
        registry.next_attempt = sequence
            .checked_add(1)
            .ok_or_else(|| errno!(EOVERFLOW, "vsock attempt space exhausted"))?;
        let message = VsockControlMessage {
            flow,
            attempt: AttemptId(((self.config.attempt_epoch as u64) << 32) | sequence as u64),
            kind: VsockControlKind::ConnectOffer,
        };
        registry.attempts.push(Attempt {
            message,
            socket: Arc::downgrade(socket),
            listener: None,
            deadline: MonotonicClock::get().read_time() + CONNECT_TIMEOUT,
        });
        // Allocate the sequence and queue its offer under the same lock: the host
        // requires strictly increasing offers even with concurrent connect calls.
        registry.commands.push_back(message);
        drop(registry);
        self.signal.notify();
        Ok(())
    }
    pub(super) fn queue_control(&self, message: VsockControlMessage) {
        let mut registry = self.registry.lock();
        // Only bounded control processing generates these commands. External
        // callers can enqueue at most one offer per admitted attempt.
        assert!(
            registry.commands.len() < COMMAND_LIMIT,
            "TypedIO vsock control backlog overflow"
        );
        registry.commands.push_back(message);
        drop(registry);
        self.signal.notify();
    }

    fn finish_attempt(&self, flow: Flow, attempt: AttemptId) -> Option<Attempt> {
        let mut registry = self.registry.lock();
        let index = registry.attempts.iter().position(|pending_attempt| {
            pending_attempt.message.flow == flow.reverse()
                && pending_attempt.message.attempt == attempt
        })?;
        Some(registry.attempts.swap_remove(index))
    }

    fn fail_attempt(&self, flow: Flow, attempt: AttemptId, error: Errno) {
        if let Some(pending_attempt) = self.finish_attempt(flow, attempt) {
            if let Some(socket) = pending_attempt.socket.upgrade() {
                socket.fail(error);
            }
            if let Some(parent) = pending_attempt.listener.and_then(|parent| parent.upgrade()) {
                parent.pollee.notify(IoEvents::IN);
            }
        }
    }

    fn handle_event(self: &Arc<Self>, event: VsockEvent) {
        match event {
            VsockEvent::Control(message) if message.kind == VsockControlKind::ConnectOffer => {
                self.handle_offer(message)
            }
            VsockEvent::Established {
                flow,
                attempt,
                tx,
                rx,
            } => self.on_established(flow, attempt, tx, rx),
            VsockEvent::Failed {
                flow,
                attempt,
                error,
            } => self.fail_attempt(flow, attempt, errno(error)),
            _ => (),
        }
    }

    fn reset(&self, flow: Flow, attempt: AttemptId) {
        self.queue_control(VsockControlMessage {
            flow: flow.reverse(),
            attempt,
            kind: VsockControlKind::Reset,
        });
    }

    fn on_established(
        self: &Arc<Self>,
        flow: Flow,
        attempt: AttemptId,
        tx: typed_io::Producer,
        rx: typed_io::Consumer,
    ) {
        let pending_attempt = self.finish_attempt(flow, attempt);
        let socket = pending_attempt
            .as_ref()
            .and_then(|pending_attempt| pending_attempt.socket.upgrade());
        let Some(socket) = socket else {
            // Closing undeliverable roles also releases the peer route.
            drop((tx, rx));
            self.reset(flow, attempt);
            return;
        };
        let peer = VsockSocketAddr {
            cid: flow.source.cid.0,
            port: flow.source.port.0,
        };
        match Connected::new(
            tx,
            rx,
            socket.pollee.clone(),
            socket.polled.clone(),
            peer,
            self.clone(),
            VsockControlMessage {
                flow: flow.reverse(),
                attempt,
                kind: VsockControlKind::Shutdown(ShutdownDirection::Both),
            },
        ) {
            Ok(connection) => {
                let mut state = socket.state.lock();
                if matches!(state.phase, Phase::Connecting) {
                    state.phase = Phase::Connected(connection);
                }
                drop(state);
                socket.pollee.notify(IoEvents::OUT);
            }
            Err(_) => {
                socket.fail(Errno::ENOBUFS);
                self.reset(flow, attempt);
            }
        }
        if let Some(parent) = pending_attempt
            .and_then(|pending_attempt| pending_attempt.listener)
            .and_then(|parent| parent.upgrade())
        {
            parent.pollee.notify(IoEvents::IN);
        }
    }

    fn handle_offer(self: &Arc<Self>, message: VsockControlMessage) {
        let listener = self
            .registry
            .lock()
            .listeners
            .get(&message.flow.destination.port.0)
            .and_then(Weak::upgrade);
        let accepted = listener
            .as_ref()
            .is_some_and(|listener| self.admit(listener, &message));
        self.queue_control(VsockControlMessage {
            flow: message.flow.reverse(),
            attempt: message.attempt,
            kind: if accepted {
                VsockControlKind::ConnectAccept
            } else {
                VsockControlKind::ConnectReject(VsockError::Refused)
            },
        });
    }

    fn admit(self: &Arc<Self>, listener: &Arc<Core>, message: &VsockControlMessage) -> bool {
        let mut state = listener.state.lock();
        let binding = state.binding.clone();
        let Phase::Listening { backlog, pending } = &mut state.phase else {
            return false;
        };
        pending.retain(|socket| !matches!(socket.state.lock().phase, Phase::Failed));
        if pending.len() >= *backlog {
            return false;
        }
        let child = Core::new(self.clone());
        {
            let mut child_state = child.state.lock();
            child_state.binding = binding;
            child_state.phase = Phase::Connecting;
        }
        let mut registry = self.registry.lock();
        if registry.attempts.len() >= self.max_flows() {
            return false;
        }
        registry.attempts.push(Attempt {
            message: VsockControlMessage {
                flow: message.flow.reverse(),
                attempt: message.attempt,
                kind: VsockControlKind::ConnectAccept,
            },
            socket: Arc::downgrade(&child),
            listener: Some(Arc::downgrade(listener)),
            deadline: MonotonicClock::get().read_time() + CONNECT_TIMEOUT,
        });
        pending.push_back(child);
        true
    }

    fn expire(&self) {
        let now = MonotonicClock::get().read_time();
        loop {
            let expired = {
                let mut registry = self.registry.lock();
                registry
                    .listeners
                    .retain(|_, socket| socket.strong_count() != 0);
                let Some(i) = registry.attempts.iter().position(|pending_attempt| {
                    pending_attempt.deadline <= now || pending_attempt.socket.strong_count() == 0
                }) else {
                    break;
                };
                registry.attempts.swap_remove(i)
            };
            if let Some(socket) = expired.socket.upgrade() {
                socket.fail(Errno::ETIMEDOUT);
            }
            if let Some(parent) = expired.listener.and_then(|parent| parent.upgrade()) {
                parent.pollee.notify(IoEvents::IN);
            }
            self.queue_control(VsockControlMessage {
                kind: VsockControlKind::Reset,
                ..expired.message
            });
        }
    }
}

fn errno(error: VsockError) -> Errno {
    match error {
        VsockError::Refused | VsockError::BacklogFull => Errno::ECONNREFUSED,
        VsockError::UnknownDestination => Errno::EHOSTUNREACH,
        VsockError::NoResources => Errno::ENOBUFS,
        VsockError::Reset => Errno::ECONNRESET,
        VsockError::Duplicate => Errno::EALREADY,
        VsockError::Invalid => Errno::EINVAL,
    }
}

fn run(driver: Arc<Driver>, rx: Queue<VsockProtocol>, tx: Queue<VsockProtocol>, _irq: IrqLine) {
    let signal = driver.signal.clone();
    let timer =
        MonotonicClock::timer_manager().create_timer(move |_: TimerGuard<'_>| signal.notify());
    let mut receives = [false; DEPTH];
    let mut sends: [Option<VsockControlMessage>; DEPTH] = [None; DEPTH];
    loop {
        driver.signal.wait.wait_until(|| {
            driver
                .signal
                .pending
                .swap(false, Ordering::AcqRel)
                .then_some(())
        });
        // Acknowledge causes before draining both control queues.
        rx.take_events();
        tx.take_events();
        for _ in 0..DEPTH {
            let Some(done) = tx.try_pop_completion() else {
                break;
            };
            let message = sends[done.tag.0 as usize]
                .take()
                .expect("untracked vsock control reply");
            let error = match done.result {
                Ok(VsockReply::ControlSent) => None,
                Ok(VsockReply::Error(e)) => Some(errno(e)),
                _ => Some(Errno::EIO),
            };
            if let Some(error) = error {
                driver.fail_attempt(message.flow.reverse(), message.attempt, error);
            }
        }
        // Deliver incoming connection events.
        for _ in 0..DEPTH {
            let Some(done) = rx.try_pop_completion() else {
                break;
            };
            receives[done.tag.0 as usize] = false;
            match done.result {
                Ok(VsockReply::Event(e)) => driver.handle_event(e),
                Err(error) => {
                    ostd::error!("TypedIO vsock receive-event completion failed: {:?}", error)
                }
                Ok(_) => ostd::error!("TypedIO vsock receive-event returned an unexpected reply"),
            }
        }
        // Retire timed-out or abandoned handshakes.
        driver.expire();

        // Maintain the receive credits independently of queued commands.
        for (tag, posted) in receives.iter_mut().enumerate() {
            if *posted {
                continue;
            }
            match rx.try_submit(VsockRequest::ReceiveEvent, RequestTag(tag as u64)) {
                Ok(_) => *posted = true,
                Err(e) if e.error == TransferError::WouldBlock => break,
                Err(e) => panic!("vsock receive submission failed: {:?}", e.error),
            }
        }
        // Submit control commands in their accepted order.
        for (tag, pending) in sends.iter_mut().enumerate() {
            if pending.is_some() {
                continue;
            }
            let Some(message) = driver.registry.lock().commands.pop_front() else {
                break;
            };
            match tx.try_submit(VsockRequest::SendControl(message), RequestTag(tag as u64)) {
                Ok(_) => *pending = Some(message),
                Err(e) if e.error == TransferError::WouldBlock => {
                    driver.registry.lock().commands.push_front(message);
                    break;
                }
                Err(_) => driver.fail_attempt(message.flow.reverse(), message.attempt, Errno::EIO),
            }
        }
        // Arm only the earliest pending handshake. Established traffic and idle
        // attachments cause no periodic worker wakeups.
        let deadline = driver
            .registry
            .lock()
            .attempts
            .iter()
            .map(|pending_attempt| pending_attempt.deadline)
            .min();
        let mut timer_guard = timer.lock();
        if let Some(deadline) = deadline {
            if timer_guard.expired_time() != deadline {
                timer_guard.set_timeout(Timeout::When(deadline));
            }
        } else {
            timer_guard.cancel();
        }
        drop(timer_guard);
        let rx_armed = rx.rearm_irq();
        let tx_armed = tx.rearm_irq();
        if !rx_armed || !tx_armed {
            driver.signal.notify();
            Task::yield_now();
        }
    }
}
