// SPDX-License-Identifier: MPL-2.0
//! Bounded CID router and host socket state. All control runs in process context.
//! Lock order: router -> posted receives -> queue metadata, or router -> pipe
//! metadata. Cancellation takes only posted receives -> queue metadata; it never
//! takes the sleeping router lock. Data copies only lock their direction.
use alloc::{collections::VecDeque, sync::Arc, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};

use typed_io::{
    RequestError,
    abi::*,
    host::{
        AcceptedRequest, Attachment, Backend, Caller, Completer, Consumer, Mutex, PipeControl,
        Producer, SpinLock,
        pipe::{Notifier, create_pipe},
    },
};
use typed_io_protocols::vsock::*;

const MAX_CONTEXTS: usize = 64;
const MAX_HOST_SOCKETS: usize = 256;
const MAX_FLOWS: usize = 1024;
const EVENT_LIMIT: usize = 256;
const EADDRINUSE: i32 = 98;
const ENOTCONN: i32 = 107;
const EINPROGRESS: i32 = 115;
const EALREADY: i32 = 114;
const ECONNREFUSED: i32 = 111;
const EHOSTUNREACH: i32 = 113;

fn reserved<T>(capacity: usize) -> Result<Vec<T>, i32> {
    let mut v = Vec::new();
    v.try_reserve_exact(capacity).map_err(|_| ENOMEM)?;
    Ok(v)
}
fn deque<T>(capacity: usize) -> Result<VecDeque<T>, i32> {
    let mut v = VecDeque::new();
    v.try_reserve_exact(capacity).map_err(|_| ENOMEM)?;
    Ok(v)
}
fn errno(error: VsockError) -> i32 {
    match error {
        VsockError::UnknownDestination => EHOSTUNREACH,
        VsockError::Refused | VsockError::BacklogFull => ECONNREFUSED,
        VsockError::Duplicate => EALREADY,
        VsockError::NoResources => ENOSPC,
        VsockError::Reset => ECONNRESET,
        VsockError::Invalid => EINVAL,
    }
}
struct Context {
    cid: u32,
    generation: u64,
    last_attempt: u64,
    caller: Option<Caller>,
    config: VsockConfig,
    events: VecDeque<VsockEvent>,
    receives: Arc<SpinLock<VecDeque<Completer<VsockProtocol>>>>,
}
struct Connection {
    flow: Flow,
    attempt: AttemptId,
    controls: Option<[PipeControl; 2]>,
}
/// Host file's connected object; independent direction locks permit full duplex.
pub struct Connected {
    pub local: Address,
    pub peer: Address,
    tx: Mutex<Producer>,
    rx: Mutex<Consumer>,
    controls: [PipeControl; 2],
    polled: AtomicBool,
}
impl Connected {
    fn new(
        local: Address,
        peer: Address,
        tx: Producer,
        rx: Consumer,
        controls: [PipeControl; 2],
        notifier: Arc<dyn Notifier>,
    ) -> Result<Arc<Self>, i32> {
        tx.set_notifier(Some(notifier.clone()));
        rx.set_notifier(Some(notifier));
        Arc::try_new(Self {
            local,
            peer,
            tx: Mutex::new(tx).map_err(|e| e.errno())?,
            rx: Mutex::new(rx).map_err(|e| e.errno())?,
            controls,
            polled: AtomicBool::new(false),
        })
        .map_err(|_| ENOMEM)
    }
    pub fn read(&self, user: u64, len: usize) -> Result<usize, i32> {
        if len == 0 {
            return Ok(0);
        }
        let mut rx = self.rx.lock();
        let ready = rx.readiness();
        if ready.flags & 2 == 0 && ready.flags & 4 != 0 {
            return Ok(0);
        }
        let Some(mut r) = rx.try_reserve(len)? else {
            return Ok(0);
        };
        let n = r.consume_to_user(user, len);
        r.commit(n)?;
        if n == 0 {
            return Err(EFAULT);
        }
        if n < len && self.polled.load(Ordering::Relaxed) {
            // Short I/O is a not-ready observation for edge-triggered polling.
            // Requests use poll's threshold and report racing progress immediately.
            let _ = self.request(1, false);
        }
        Ok(n)
    }
    pub fn write(&self, user: u64, len: usize) -> Result<usize, i32> {
        if len == 0 {
            return Ok(0);
        }
        let mut tx = self.tx.lock();
        let mut r = tx.try_reserve(len)?;
        let n = r.produce_from_user(user, len);
        r.commit(n)?;
        if n == 0 {
            return Err(EFAULT);
        }
        if n < len && self.polled.load(Ordering::Relaxed) {
            let _ = self.request(1, true);
        }
        Ok(n)
    }
    /// Requests one notification before a file task sleeps or returns EAGAIN.
    pub fn request(&self, len: usize, write: bool) -> Result<(), i32> {
        if write {
            let capacity = self.controls[0].producer_readiness().capacity as usize;
            self.controls[0].request_producer(len.min(capacity / 2).max(1))
        } else {
            self.controls[1].request_consumer(1)
        }
    }
    pub fn poll(&self) -> u32 {
        self.polled.store(true, Ordering::Relaxed);
        let tx = self.controls[0].producer_readiness();
        let rx = self.controls[1].consumer_readiness();
        let mut mask = 0;
        if rx.bytes != 0 || rx.flags != 0 {
            mask |= 0x1 | 0x40;
        } else {
            let _ = self.controls[1].request_consumer(1);
        }
        if tx.bytes != 0 || tx.flags != 0 {
            mask |= 0x4 | 0x100;
        } else {
            let _ = self.controls[0].request_producer(1);
        }
        if rx.flags & 5 != 0 {
            mask |= 0x2000;
        }
        if (rx.flags | tx.flags) & 2 != 0 {
            mask |= 0x8 | 0x10;
        }
        if rx.flags & 5 != 0 && tx.flags & 5 != 0 {
            mask |= 0x10;
        }
        mask
    }
    fn shutdown(&self, how: ShutdownDirection) {
        // Close the receiving role first. A peer that then reads end-of-file
        // from the sending role already gets EPIPE for its own writes.
        if matches!(how, ShutdownDirection::Receive | ShutdownDirection::Both) {
            self.controls[1].close_consumer();
        }
        if matches!(how, ShutdownDirection::Send | ShutdownDirection::Both) {
            self.controls[0].close_producer();
        }
    }
    pub fn reset(&self) {
        for p in &self.controls {
            p.reset();
        }
    }
}
enum SocketState {
    Idle,
    Listening {
        backlog: usize,
        pending: VecDeque<Arc<Connected>>,
    },
    Connecting {
        flow: Flow,
        attempt: AttemptId,
    },
    Connected(Arc<Connected>),
    Failed(i32),
}
struct HostSocket {
    id: u64,
    port: u32,
    notifier: Arc<dyn Notifier>,
    state: SocketState,
    waiting: bool,
    polled: bool,
}
impl HostSocket {
    fn notify(&mut self) {
        if core::mem::take(&mut self.waiting) {
            self.notifier.notify();
        }
    }
}
struct State {
    next: u64,
    ephemeral: u32,
    contexts: Vec<Context>,
    flows: Vec<Connection>,
    sockets: Vec<HostSocket>,
}
pub struct Router {
    state: Mutex<State>,
}
pub struct VsockBackend {
    router: Arc<Router>,
    cid: u32,
    generation: u64,
    receives: Arc<SpinLock<VecDeque<Completer<VsockProtocol>>>>,
}
impl Router {
    pub fn new() -> Result<Arc<Self>, i32> {
        Arc::try_new(Self {
            state: Mutex::new(State {
                next: 1,
                ephemeral: 49152,
                contexts: reserved(MAX_CONTEXTS)?,
                flows: reserved(MAX_FLOWS)?,
                sockets: reserved(MAX_HOST_SOCKETS)?,
            })
            .map_err(|e| e.errno())?,
        })
        .map_err(|_| ENOMEM)
    }
    pub fn attachment(
        self: &Arc<Self>,
        id: u32,
        mut config: VsockConfig,
    ) -> Result<Attachment, i32> {
        if config.cid < 3
            || config.cid == u32::MAX
            || config.max_flows == 0
            || config.max_flows > 128
            || !(4096..=MAX_PIPE_CAPACITY).contains(&(config.pipe_capacity as usize))
            || !config.pipe_capacity.is_power_of_two()
            || config.max_control_queues < 2
            || config.max_control_queues > 2
            || config.max_control_queue_depth == 0
            || config.max_control_queue_depth > MAX_DEPTH
        {
            return Err(EINVAL);
        }
        let events = deque(EVENT_LIMIT)?;
        let receives = Arc::try_new(SpinLock::new(deque(EVENT_LIMIT)?).map_err(|e| e.errno())?)
            .map_err(|_| ENOMEM)?;
        let generation = {
            let mut s = self.state.lock();
            if s.contexts.iter().any(|c| c.cid == config.cid) {
                return Err(EADDRINUSE);
            }
            if s.contexts.len() == MAX_CONTEXTS {
                return Err(ENOSPC);
            }
            let generation = s.id()?;
            config.attempt_epoch = u32::try_from(generation).map_err(|_| EOVERFLOW)?;
            s.contexts.push(Context {
                cid: config.cid,
                generation,
                last_attempt: 0,
                caller: None,
                config,
                events,
                receives: receives.clone(),
            });
            generation
        };
        Attachment::new::<VsockProtocol, _>(
            id,
            VsockBackend {
                router: self.clone(),
                cid: config.cid,
                generation,
                receives,
            },
            config,
            2,
        )
    }
    pub fn open(&self, notifier: Arc<dyn Notifier>) -> Result<u64, i32> {
        let mut s = self.state.lock();
        if s.sockets.len() == MAX_HOST_SOCKETS {
            return Err(ENOSPC);
        }
        let id = s.id()?;
        s.sockets.push(HostSocket {
            id,
            port: 0,
            notifier,
            state: SocketState::Idle,
            waiting: false,
            polled: false,
        });
        Ok(id)
    }
    pub fn bind(&self, id: u64, port: u32) -> Result<(), i32> {
        let mut s = self.state.lock();
        let i = s.socket(id)?;
        if s.sockets[i].port != 0 || !matches!(s.sockets[i].state, SocketState::Idle) {
            return Err(EINVAL);
        }
        let port = if port == 0 { s.port()? } else { port };
        if port == u32::MAX || s.sockets.iter().any(|h| h.port == port) {
            return Err(EADDRINUSE);
        }
        s.sockets[i].port = port;
        Ok(())
    }
    pub fn listen(&self, id: u64, backlog: u32) -> Result<(), i32> {
        if backlog == 0 || backlog > 128 {
            return Err(EINVAL);
        }
        let pending = deque(backlog as usize)?;
        let mut s = self.state.lock();
        let i = s.socket(id)?;
        if s.sockets[i].port == 0 || !matches!(s.sockets[i].state, SocketState::Idle) {
            return Err(EINVAL);
        }
        s.sockets[i].state = SocketState::Listening {
            backlog: backlog as usize,
            pending,
        };
        Ok(())
    }
    pub fn connect(&self, id: u64, peer: Address) -> Result<(), i32> {
        let mut s = self.state.lock();
        let i = s.socket(id)?;
        if !matches!(s.sockets[i].state, SocketState::Idle) {
            return Err(EALREADY);
        }
        if s.sockets[i].port == 0 {
            s.sockets[i].port = s.port()?;
        }
        let flow = Flow {
            source: Address {
                cid: ContextId(HOST_CID),
                port: Port(s.sockets[i].port),
            },
            destination: peer,
        };
        let attempt = AttemptId(s.id()?);
        s.sockets[i].state = SocketState::Connecting { flow, attempt };
        if let Err(e) = s.control(VsockControlMessage {
            flow,
            attempt,
            kind: VsockControlKind::ConnectOffer,
        }) {
            s.sockets[i].state = SocketState::Failed(errno(e));
            return Err(errno(e));
        }
        if matches!(s.sockets[i].state, SocketState::Connected(_)) {
            Ok(())
        } else {
            Err(EINPROGRESS)
        }
    }
    pub fn status(&self, id: u64) -> Result<(), i32> {
        let mut s = self.state.lock();
        let i = s.socket(id)?;
        let h = &mut s.sockets[i];
        match &h.state {
            SocketState::Connected(_) => Ok(()),
            SocketState::Failed(e) => Err(*e),
            SocketState::Connecting { .. } => {
                h.waiting = true;
                Err(EINPROGRESS)
            }
            _ => Err(ENOTCONN),
        }
    }
    pub fn connected(&self, id: u64) -> Result<Arc<Connected>, i32> {
        let s = self.state.lock();
        match &s.sockets[s.socket(id)?].state {
            SocketState::Connected(c) => Ok(c.clone()),
            SocketState::Failed(e) => Err(*e),
            _ => Err(ENOTCONN),
        }
    }
    pub fn accept(&self, id: u64, notifier: Arc<dyn Notifier>) -> Result<(u64, Address), i32> {
        let mut s = self.state.lock();
        let i = s.socket(id)?;
        if s.sockets.len() == MAX_HOST_SOCKETS {
            return Err(ENOSPC);
        }
        let new_id = s.id()?;
        let SocketState::Listening { pending, .. } = &mut s.sockets[i].state else {
            return Err(EINVAL);
        };
        let Some(c) = pending.pop_front() else {
            s.sockets[i].waiting = true;
            return Err(EAGAIN);
        };
        // Accept consumes the listener's edge without necessarily seeing EAGAIN.
        // The router lock serializes this one-shot request with new connections.
        if s.sockets[i].polled {
            s.sockets[i].waiting = true;
            if matches!(&s.sockets[i].state, SocketState::Listening { pending, .. } if !pending.is_empty())
            {
                s.sockets[i].notify();
            }
        }
        c.tx.lock().set_notifier(Some(notifier.clone()));
        c.rx.lock().set_notifier(Some(notifier.clone()));
        let peer = c.peer;
        let port = c.local.port.0;
        s.sockets.push(HostSocket {
            id: new_id,
            port,
            notifier,
            state: SocketState::Connected(c),
            waiting: false,
            polled: false,
        });
        Ok((new_id, peer))
    }
    pub fn name(&self, id: u64, peer: bool) -> Result<Address, i32> {
        let s = self.state.lock();
        let h = &s.sockets[s.socket(id)?];
        if peer {
            match &h.state {
                SocketState::Connected(c) => Ok(c.peer),
                _ => Err(ENOTCONN),
            }
        } else {
            Ok(Address {
                cid: ContextId(HOST_CID),
                port: Port(h.port),
            })
        }
    }
    pub fn shutdown(&self, id: u64, how: ShutdownDirection) -> Result<(), i32> {
        self.connected(id)?.shutdown(how);
        Ok(())
    }
    pub fn poll(&self, id: u64) -> u32 {
        let mut s = self.state.lock();
        let Ok(i) = s.socket(id) else {
            return 0x18;
        };
        s.sockets[i].polled = true;
        match &s.sockets[i].state {
            SocketState::Connected(c) => c.poll(),
            SocketState::Failed(_) => 0x1c,
            SocketState::Listening { pending, .. } if !pending.is_empty() => 0x41,
            _ => {
                s.sockets[i].waiting = true;
                0
            }
        }
    }
    pub fn close(&self, id: u64) {
        let mut s = self.state.lock();
        let Ok(i) = s.socket(id) else {
            return;
        };
        let h = s.sockets.swap_remove(i);
        match h.state {
            SocketState::Connected(c) => {
                c.shutdown(ShutdownDirection::Both);
            }
            SocketState::Connecting { flow, attempt } => {
                s.reset(flow, attempt, VsockError::Reset);
            }
            SocketState::Listening { pending, .. } => {
                for c in pending {
                    c.reset();
                }
            }
            _ => {}
        }
        s.reap();
    }
}
impl State {
    fn id(&mut self) -> Result<u64, i32> {
        let id = self.next;
        if id > i64::MAX as u64 {
            return Err(EOVERFLOW);
        }
        self.next = self.next.checked_add(1).ok_or(EOVERFLOW)?;
        Ok(id)
    }
    fn socket(&self, id: u64) -> Result<usize, i32> {
        self.sockets.iter().position(|h| h.id == id).ok_or(ENOENT)
    }
    fn port(&mut self) -> Result<u32, i32> {
        for _ in 0..MAX_HOST_SOCKETS + 1 {
            let p = self.ephemeral;
            self.ephemeral = if p == u32::MAX - 1 { 49152 } else { p + 1 };
            if !self.sockets.iter().any(|h| h.port == p) {
                return Ok(p);
            }
        }
        Err(ENOSPC)
    }
    fn context(&self, cid: u32) -> Option<usize> {
        self.contexts.iter().position(|c| c.cid == cid)
    }
    fn reap(&mut self) {
        self.flows.retain(|f| {
            !f.controls
                .as_ref()
                .is_some_and(|p| p.iter().all(PipeControl::is_closed))
        });
    }
    fn admission_room(&self, cid: u32) -> bool {
        self.context(cid).is_none_or(|i| {
            let active = self
                .flows
                .iter()
                .filter(|f| f.flow.source.cid.0 == cid || f.flow.destination.cid.0 == cid)
                .count();
            // Each active flow reserves an additional terminal-event slot.
            self.contexts[i].events.len() + active + 2 <= EVENT_LIMIT
        })
    }
    fn room(&self, cid: u32) -> bool {
        cid == HOST_CID
            || self
                .context(cid)
                .is_some_and(|i| self.contexts[i].events.len() < EVENT_LIMIT)
    }
    fn emit(&mut self, cid: u32, event: VsockEvent) -> Result<(), VsockError> {
        if cid == HOST_CID {
            return self.host_event(event);
        }
        let i = self.context(cid).ok_or(VsockError::UnknownDestination)?;
        let c = &mut self.contexts[i];
        let mut receives = c.receives.lock();
        while let Some(receive) = receives.pop_front() {
            if receive.is_cancelled() {
                receive.finish_error(RequestError::Cancelled);
                continue;
            }
            receive.finish(VsockReply::Event(event));
            return Ok(());
        }
        if c.events.len() == EVENT_LIMIT {
            return Err(VsockError::NoResources);
        }
        c.events.push_back(event);
        Ok(())
    }
    fn host_event(&mut self, event: VsockEvent) -> Result<(), VsockError> {
        match event {
            VsockEvent::Control(m) if m.kind == VsockControlKind::ConnectOffer => {
                let i = self
                    .sockets
                    .iter()
                    .position(|h| {
                        h.port == m.flow.destination.port.0
                            && matches!(h.state, SocketState::Listening { .. })
                    })
                    .ok_or(VsockError::Refused)?;
                if let SocketState::Listening { backlog, pending } = &self.sockets[i].state
                    && pending.len() >= *backlog
                {
                    return Err(VsockError::BacklogFull);
                }
                self.establish(m.flow.reverse(), m.attempt)
            }
            VsockEvent::Established {
                flow,
                attempt,
                tx,
                rx,
            } => {
                let connection = self
                    .flows
                    .iter()
                    .find(|f| f.attempt == attempt && (f.flow == flow || f.flow == flow.reverse()))
                    .ok_or(VsockError::Invalid)?;
                let controls = connection.controls.as_ref().ok_or(VsockError::Invalid)?;
                let controls = if connection.flow.source == flow.destination {
                    [controls[0].clone(), controls[1].clone()]
                } else {
                    [controls[1].clone(), controls[0].clone()]
                };
                let i = self
                    .sockets
                    .iter()
                    .position(|h| {
                        h.port == flow.destination.port.0
                            && match h.state {
                                SocketState::Connecting {
                                    flow: f,
                                    attempt: a,
                                } => f == flow.reverse() && a == attempt,
                                SocketState::Listening { .. } => true,
                                _ => false,
                            }
                    })
                    .ok_or(VsockError::Refused)?;
                let c = Connected::new(
                    flow.destination,
                    flow.source,
                    tx,
                    rx,
                    controls,
                    self.sockets[i].notifier.clone(),
                )
                .map_err(|_| VsockError::NoResources)?;
                let polled = self.sockets[i].polled;
                match &mut self.sockets[i].state {
                    SocketState::Listening { backlog, pending } => {
                        if pending.len() >= *backlog {
                            return Err(VsockError::BacklogFull);
                        }
                        pending.push_back(c);
                    }
                    state => {
                        c.polled.store(polled, Ordering::Relaxed);
                        *state = SocketState::Connected(c);
                    }
                }
                self.sockets[i].notify();
                Ok(())
            }
            VsockEvent::Failed {
                flow,
                attempt,
                error,
            } => {
                for h in &mut self.sockets {
                    if matches!(h.state,SocketState::Connecting {flow:f,attempt:a} if f==flow.reverse() && a==attempt)
                    {
                        h.state = SocketState::Failed(errno(error));
                        h.notify();
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    fn reset(&mut self, flow: Flow, attempt: AttemptId, error: VsockError) {
        if let Some(i) = self
            .flows
            .iter()
            .position(|f| f.attempt == attempt && (f.flow == flow || f.flow == flow.reverse()))
        {
            let f = self.flows.swap_remove(i);
            if let Some(p) = f.controls {
                for p in p {
                    p.reset();
                }
            }
            // Supersede undelivered offers/establishments, freeing event capacity.
            for c in &mut self.contexts {
                c.events.retain(|e| !event_matches(e, f.flow, attempt));
            }
            let _ = self.emit(
                f.flow.source.cid.0,
                VsockEvent::Failed {
                    flow: f.flow.reverse(),
                    attempt,
                    error,
                },
            );
            let _ = self.emit(
                f.flow.destination.cid.0,
                VsockEvent::Failed {
                    flow: f.flow,
                    attempt,
                    error,
                },
            );
        }
    }
    fn establish(&mut self, flow: Flow, attempt: AttemptId) -> Result<(), VsockError> {
        let i = self
            .flows
            .iter()
            .position(|f| f.flow == flow.reverse() && f.attempt == attempt)
            .ok_or(VsockError::Invalid)?;
        if self.flows[i].controls.is_some() {
            return Err(VsockError::Duplicate);
        }
        if !self.room(flow.source.cid.0) || !self.room(flow.destination.cid.0) {
            return Err(VsockError::NoResources);
        }
        let cap = |cid| {
            self.context(cid)
                .map(|i| self.contexts[i].config.pipe_capacity as usize)
                .unwrap_or(DEFAULT_PIPE_CAPACITY)
        };
        let capacity = cap(flow.source.cid.0).min(cap(flow.destination.cid.0));
        let (atx, brx, a) = create_pipe(capacity).map_err(|_| VsockError::NoResources)?;
        let (btx, arx, b) = create_pipe(capacity).map_err(|_| VsockError::NoResources)?;
        self.flows[i].controls = Some([a, b]);
        // Stored orientation is initiator -> acceptor; flow is acceptor -> initiator.
        self.emit(
            flow.destination.cid.0,
            VsockEvent::Established {
                flow,
                attempt,
                tx: atx,
                rx: arx,
            },
        )?;
        self.emit(
            flow.source.cid.0,
            VsockEvent::Established {
                flow: flow.reverse(),
                attempt,
                tx: btx,
                rx: brx,
            },
        )
    }
    fn control(&mut self, m: VsockControlMessage) -> Result<(), VsockError> {
        let Flow {
            source,
            destination,
        } = m.flow;
        if source.port.0 == 0
            || destination.port.0 == 0
            || source.port.0 == u32::MAX
            || destination.port.0 == u32::MAX
            || source == destination
            || m.attempt.0 == 0
        {
            return Err(VsockError::Invalid);
        }
        match m.kind {
            VsockControlKind::ConnectOffer => {
                if let Some(i) = self.context(source.cid.0) {
                    let c = &mut self.contexts[i];
                    if m.attempt.0 >> 32 != c.config.attempt_epoch as u64 || m.attempt.0 as u32 == 0
                    {
                        return Err(VsockError::Invalid);
                    }
                    if m.attempt.0 <= c.last_attempt {
                        return Err(VsockError::Duplicate);
                    }
                    c.last_attempt = m.attempt.0;
                }
                self.reap();
                if destination.cid.0 != HOST_CID && self.context(destination.cid.0).is_none() {
                    return Err(VsockError::UnknownDestination);
                }
                if self
                    .flows
                    .iter()
                    .any(|f| f.flow == m.flow || f.flow == m.flow.reverse())
                {
                    return Err(VsockError::Duplicate);
                }
                if self.flows.len() == MAX_FLOWS
                    || [source.cid.0, destination.cid.0].iter().any(|cid| {
                        let max = self
                            .context(*cid)
                            .map(|i| self.contexts[i].config.max_flows as usize)
                            .unwrap_or(128);
                        self.flows
                            .iter()
                            .filter(|f| {
                                f.flow.source.cid.0 == *cid || f.flow.destination.cid.0 == *cid
                            })
                            .count()
                            >= max
                    })
                {
                    return Err(VsockError::NoResources);
                }
                if !self.admission_room(source.cid.0) || !self.admission_room(destination.cid.0) {
                    return Err(VsockError::NoResources);
                }
                self.flows.push(Connection {
                    flow: m.flow,
                    attempt: m.attempt,
                    controls: None,
                });
                if let Err(e) = self.emit(destination.cid.0, VsockEvent::Control(m)) {
                    self.reset(m.flow, m.attempt, e);
                    return Err(e);
                }
                Ok(())
            }
            VsockControlKind::ConnectAccept => {
                let r = self.establish(m.flow, m.attempt);
                if let Err(e) = r
                    && e != VsockError::Duplicate
                {
                    self.reset(m.flow, m.attempt, e);
                }
                r
            }
            VsockControlKind::Reset => {
                self.reset(m.flow, m.attempt, VsockError::Reset);
                Ok(())
            }
            VsockControlKind::ConnectReject(error) => {
                if !matches!(
                    error,
                    VsockError::Refused | VsockError::BacklogFull | VsockError::NoResources
                ) {
                    return Err(VsockError::Invalid);
                }
                if !self.flows.iter().any(|f| {
                    f.flow == m.flow.reverse() && f.attempt == m.attempt && f.controls.is_none()
                }) {
                    return Err(VsockError::Invalid);
                }
                self.reset(m.flow, m.attempt, error);
                Ok(())
            }
            VsockControlKind::Shutdown(how) => {
                let f = self
                    .flows
                    .iter()
                    .find(|f| {
                        f.attempt == m.attempt && (f.flow == m.flow || f.flow == m.flow.reverse())
                    })
                    .ok_or(VsockError::Invalid)?;
                let p = f.controls.as_ref().ok_or(VsockError::Invalid)?;
                let tx = usize::from(f.flow != m.flow);
                // Close the receiving role first, as socket close does: a peer
                // that reads end-of-file must already get EPIPE for its writes.
                if matches!(how, ShutdownDirection::Receive | ShutdownDirection::Both) {
                    p[1 - tx].close_consumer();
                }
                if matches!(how, ShutdownDirection::Send | ShutdownDirection::Both) {
                    p[tx].close_producer();
                }
                // Pipes carry durable terminal state even if control-event capacity is exhausted.
                self.reap();
                Ok(())
            }
        }
    }
}
fn event_matches(e: &VsockEvent, flow: Flow, attempt: AttemptId) -> bool {
    let (f, a) = match e {
        VsockEvent::Control(m) => (m.flow, m.attempt),
        VsockEvent::Established { flow, attempt, .. }
        | VsockEvent::Failed { flow, attempt, .. } => (*flow, *attempt),
    };
    a == attempt && (f == flow || f == flow.reverse())
}
impl Backend<VsockProtocol> for VsockBackend {
    fn handle(&self, request: AcceptedRequest<VsockProtocol>) {
        let caller = request.caller();
        let (message, done) = request.into_parts();
        let mut s = self.router.state.lock();
        let Some(i) = s.context(self.cid) else {
            done.finish_error(RequestError::Cancelled);
            return;
        };
        let c = &mut s.contexts[i];
        if c.generation != self.generation || c.caller.is_some_and(|v| v != caller) {
            done.finish(VsockReply::Error(VsockError::Invalid));
            return;
        }
        c.caller = Some(caller);
        match message {
            VsockRequest::ReceiveEvent => {
                let mut receives = c.receives.lock();
                // Serialize insertion with cancellation's scan. If the callback
                // ran before dispatch reached us, the flag still prevents retention.
                if done.is_cancelled() {
                    done.finish_error(RequestError::Cancelled);
                    return;
                }
                if let Some(e) = c.events.pop_front() {
                    done.finish(VsockReply::Event(e));
                } else if receives.len() < EVENT_LIMIT {
                    receives.push_back(done);
                } else {
                    done.finish(VsockReply::Error(VsockError::NoResources));
                }
            }
            VsockRequest::SendControl(m) => {
                let r = if m.flow.source.cid.0 != self.cid {
                    Err(VsockError::Invalid)
                } else {
                    s.control(m)
                };
                done.finish(r.map_or_else(VsockReply::Error, |()| VsockReply::ControlSent));
            }
        }
    }
    fn cancelled(&self) {
        // Bounded by EVENT_LIMIT, with no sleeping router lock or allocation.
        self.receives
            .lock()
            .retain(|receive| !receive.is_cancelled());
    }
    fn detached(&self, _: Caller) {
        self.remove();
    }
}
impl VsockBackend {
    fn remove(&self) {
        let mut s = self.router.state.lock();
        let Some(i) = s.context(self.cid) else {
            return;
        };
        if s.contexts[i].generation != self.generation {
            return;
        }
        let c = s.contexts.swap_remove(i);
        while let Some(r) = c.receives.lock().pop_front() {
            r.finish_error(RequestError::Cancelled);
        }
        while let Some(f) = s
            .flows
            .iter()
            .find(|f| f.flow.source.cid.0 == self.cid || f.flow.destination.cid.0 == self.cid)
        {
            let (flow, attempt) = (f.flow, f.attempt);
            s.reset(flow, attempt, VsockError::Reset);
        }
    }
}
impl Drop for VsockBackend {
    fn drop(&mut self) {
        self.remove();
    }
}
