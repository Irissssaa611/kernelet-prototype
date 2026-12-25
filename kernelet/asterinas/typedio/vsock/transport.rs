// SPDX-License-Identifier: MPL-2.0
//! Two control queues, bounded admission, and attachment-wide attempt sequencing.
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

const DEPTH: usize = 32;
const COMMAND_LIMIT: usize = 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
static DRIVER: Once<Arc<Driver>> = Once::new();

pub(super) struct Signal {
    pending: AtomicBool,
    wait: WaitQueue,
}
impl Signal {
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
    pub(super) signal: Arc<Signal>,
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
        config.cid >= 3
            && config.attempt_epoch != 0
            && config.max_flows <= 128
            && config.max_control_queues >= 2
            && config.max_control_queue_depth >= DEPTH as u32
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
            next_port: 49152,
            next_attempt: 1,
        }),
        signal: Arc::new(Signal {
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
    pub(super) fn cid(&self) -> u32 {
        self.config.cid
    }
    pub(super) fn max_flows(&self) -> usize {
        self.config.max_flows as usize
    }
    pub(super) fn bind(&self, requested: u32) -> Result<Arc<Binding>> {
        let mut r = self.registry.lock();
        r.ports.retain(|_, p| p.strong_count() != 0);
        if r.ports.len() >= self.max_flows() {
            return Err(errno!(ENOBUFS, "too many vsock bindings"));
        }
        let port = if requested == u32::MAX || requested == 0 {
            loop {
                let p = r.next_port;
                r.next_port = if p == u32::MAX - 1 { 49152 } else { p + 1 };
                if !r.ports.contains_key(&p) {
                    break p;
                }
            }
        } else {
            requested
        };
        if r.ports.contains_key(&port) {
            return Err(errno!(EADDRINUSE, "vsock port is in use"));
        }
        let binding = Arc::new(Binding { port });
        r.ports.insert(port, Arc::downgrade(&binding));
        Ok(binding)
    }
    pub(super) fn listen(&self, port: u32, socket: &Arc<Core>) {
        self.registry
            .lock()
            .listeners
            .insert(port, Arc::downgrade(socket));
    }
    pub(super) fn connect(&self, socket: &Arc<Core>, flow: Flow) -> Result<()> {
        let mut r = self.registry.lock();
        if r.attempts.len() >= self.max_flows() || r.commands.len() == COMMAND_LIMIT {
            return Err(errno!(ENOBUFS, "vsock connection admission exhausted"));
        }
        let sequence = r.next_attempt;
        r.next_attempt = sequence
            .checked_add(1)
            .ok_or_else(|| errno!(EOVERFLOW, "vsock attempt space exhausted"))?;
        let message = VsockControlMessage {
            flow,
            attempt: AttemptId(((self.config.attempt_epoch as u64) << 32) | sequence as u64),
            kind: VsockControlKind::ConnectOffer,
        };
        r.attempts.push(Attempt {
            message,
            socket: Arc::downgrade(socket),
            listener: None,
            deadline: MonotonicClock::get().read_time() + CONNECT_TIMEOUT,
        });
        // Allocate the sequence and queue its offer under the same lock: the host
        // requires strictly increasing offers even with concurrent connect calls.
        r.commands.push_back(message);
        drop(r);
        self.signal.notify();
        Ok(())
    }
    pub(super) fn command(&self, m: VsockControlMessage) {
        let mut r = self.registry.lock();
        // Only bounded control processing generates these commands. External
        // callers can enqueue at most one offer per admitted attempt.
        assert!(
            r.commands.len() < COMMAND_LIMIT,
            "TypedIO vsock control backlog overflow"
        );
        r.commands.push_back(m);
        drop(r);
        self.signal.notify();
    }
    fn finish_attempt(&self, flow: Flow, attempt: AttemptId) -> Option<Attempt> {
        let mut r = self.registry.lock();
        let index = r
            .attempts
            .iter()
            .position(|a| a.message.flow == flow.reverse() && a.message.attempt == attempt)?;
        Some(r.attempts.swap_remove(index))
    }
    fn failed(&self, flow: Flow, attempt: AttemptId, error: Errno) {
        if let Some(a) = self.finish_attempt(flow, attempt) {
            if let Some(socket) = a.socket.upgrade() {
                socket.fail(error);
            }
            if let Some(parent) = a.listener.and_then(|p| p.upgrade()) {
                parent.pollee.notify(IoEvents::IN);
            }
        }
    }
    fn event(self: &Arc<Self>, event: VsockEvent) {
        match event {
            VsockEvent::Control(m) if m.kind == VsockControlKind::ConnectOffer => self.offer(m),
            VsockEvent::Established {
                flow,
                attempt,
                tx,
                rx,
            } => {
                let a = self.finish_attempt(flow, attempt);
                let socket = a.as_ref().and_then(|a| a.socket.upgrade());
                if let Some(socket) = socket {
                    let peer = VsockSocketAddr {
                        cid: flow.source.cid.0,
                        port: flow.source.port.0,
                    };
                    match Connected::new(
                        tx,
                        rx,
                        socket.pollee.clone(),
                        peer,
                        self.clone(),
                        VsockControlMessage {
                            flow: flow.reverse(),
                            attempt,
                            kind: VsockControlKind::Shutdown(ShutdownDirection::Both),
                        },
                    ) {
                        Ok(c) => {
                            let mut state = socket.state.lock();
                            if matches!(state.phase, Phase::Connecting) {
                                state.phase = Phase::Connected(c);
                            }
                            drop(state);
                            socket.pollee.notify(IoEvents::OUT);
                        }
                        Err(_) => {
                            socket.fail(Errno::ENOBUFS);
                            self.command(VsockControlMessage {
                                flow: flow.reverse(),
                                attempt,
                                kind: VsockControlKind::Reset,
                            });
                        }
                    }
                    if let Some(parent) = a.and_then(|a| a.listener).and_then(|p| p.upgrade()) {
                        parent.pollee.notify(IoEvents::IN);
                    }
                } else {
                    // Dropping undeliverable roles closes both directions. Reset
                    // also retires a stale pending route and informs the peer.
                    drop((tx, rx));
                    self.command(VsockControlMessage {
                        flow: flow.reverse(),
                        attempt,
                        kind: VsockControlKind::Reset,
                    });
                }
            }
            VsockEvent::Failed {
                flow,
                attempt,
                error,
            } => self.failed(flow, attempt, errno(error)),
            _ => (),
        }
    }
    fn offer(self: &Arc<Self>, m: VsockControlMessage) {
        let listener = self
            .registry
            .lock()
            .listeners
            .get(&m.flow.destination.port.0)
            .and_then(Weak::upgrade);
        let accepted = listener
            .as_ref()
            .and_then(|listener| {
                let mut state = listener.state.lock();
                let binding = state.binding.clone();
                let Phase::Listening { backlog, pending } = &mut state.phase else {
                    return None;
                };
                pending.retain(|s| !matches!(s.state.lock().phase, Phase::Failed));
                if pending.len() >= *backlog {
                    return None;
                }
                let child = Core::new(self.clone());
                {
                    let mut child_state = child.state.lock();
                    child_state.binding = binding;
                    child_state.phase = Phase::Connecting;
                }
                let mut r = self.registry.lock();
                if r.attempts.len() >= self.max_flows() {
                    return None;
                }
                r.attempts.push(Attempt {
                    message: VsockControlMessage {
                        flow: m.flow.reverse(),
                        attempt: m.attempt,
                        kind: VsockControlKind::ConnectAccept,
                    },
                    socket: Arc::downgrade(&child),
                    listener: Some(Arc::downgrade(listener)),
                    deadline: MonotonicClock::get().read_time() + CONNECT_TIMEOUT,
                });
                pending.push_back(child);
                Some(())
            })
            .is_some();
        self.command(VsockControlMessage {
            flow: m.flow.reverse(),
            attempt: m.attempt,
            kind: if accepted {
                VsockControlKind::ConnectAccept
            } else {
                VsockControlKind::ConnectReject(VsockError::Refused)
            },
        });
    }
    fn expire(&self) {
        let now = MonotonicClock::get().read_time();
        loop {
            let expired = {
                let mut r = self.registry.lock();
                r.listeners.retain(|_, s| s.strong_count() != 0);
                let Some(i) = r
                    .attempts
                    .iter()
                    .position(|a| a.deadline <= now || a.socket.strong_count() == 0)
                else {
                    break;
                };
                r.attempts.swap_remove(i)
            };
            if let Some(s) = expired.socket.upgrade() {
                s.fail(Errno::ETIMEDOUT);
            }
            if let Some(p) = expired.listener.and_then(|p| p.upgrade()) {
                p.pollee.notify(IoEvents::IN);
            }
            self.command(VsockControlMessage {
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
        rx.take_events();
        tx.take_events();
        for _ in 0..DEPTH {
            let Some(done) = tx.try_pop_completion() else {
                break;
            };
            let m = sends[done.tag.0 as usize]
                .take()
                .expect("untracked vsock control reply");
            let error = match done.result {
                Ok(VsockReply::ControlSent) => None,
                Ok(VsockReply::Error(e)) => Some(errno(e)),
                _ => Some(Errno::EIO),
            };
            if let Some(error) = error {
                driver.failed(m.flow.reverse(), m.attempt, error);
            }
        }
        for _ in 0..DEPTH {
            let Some(done) = rx.try_pop_completion() else {
                break;
            };
            receives[done.tag.0 as usize] = false;
            match done.result {
                Ok(VsockReply::Event(e)) => driver.event(e),
                other => {
                    let _ = other;
                    ostd::error!(
                        "TypedIO vsock receive-event completion failed; expiring pending connections"
                    );
                }
            }
        }
        driver.expire();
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
        for (tag, pending) in sends.iter_mut().enumerate() {
            if pending.is_some() {
                continue;
            }
            let Some(m) = driver.registry.lock().commands.pop_front() else {
                break;
            };
            match tx.try_submit(VsockRequest::SendControl(m), RequestTag(tag as u64)) {
                Ok(_) => *pending = Some(m),
                Err(e) if e.error == TransferError::WouldBlock => {
                    driver.registry.lock().commands.push_front(m);
                    break;
                }
                Err(_) => driver.failed(m.flow.reverse(), m.attempt, Errno::EIO),
            }
        }
        // Arm only the earliest pending handshake. Established traffic and idle
        // attachments cause no periodic worker wakeups.
        let deadline = driver
            .registry
            .lock()
            .attempts
            .iter()
            .map(|a| a.deadline)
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
