// SPDX-License-Identifier: MPL-2.0

//! Host PID representing the guest's initial process to the container manager.
//!
//! The proxy starts the sandbox bridge and keeps separate control and I/O
//! connections to the guest agent. Its event loop publishes OCI state from
//! agent replies. Independent workers handle host signals, CLI requests and
//! stdio so output backpressure can coexist with lifecycle requests.

mod streams;

use std::{
    collections::VecDeque,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, RawFd},
        unix::{
            fs::OpenOptionsExt,
            net::{UnixListener, UnixStream},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant},
};

use runkl_protocol::{self as wire, ControlReply};
use serde_json::json;

use crate::{
    agent_transport::{self, ChannelKind, Listener},
    fail,
    ipc::{self, Action},
    state::{Container, ContainerRecord, ContainerStatus},
    unix,
};

pub(crate) const PREPARATION_TIMEOUT: Duration = Duration::from_secs(90);

/// Builds a command for the installed sandbox helper or its `RUNKL_SANDBOX` override.
pub(crate) fn sandbox() -> Command {
    Command::new(
        std::env::var_os("RUNKL_SANDBOX")
            .unwrap_or_else(|| "/usr/libexec/runkl/runkl-sandbox".into()),
    )
}

/// Selects whether a helper inherits the host session or creates a new one at exec.
pub(crate) enum HostSession {
    New,
    Inherit,
}

/// Arranges for the child to inherit stdio and the listed descriptors across exec.
/// The caller keeps the descriptors open until spawn. The child also resets its
/// signal mask and selects the requested session before exec.
pub(crate) fn inherit(cmd: &mut Command, fds: Vec<RawFd>, session: HostSession) {
    // These operations only affect the forked child. No allocations or locks
    // may be used between fork and exec in a multithreaded process.
    unsafe {
        cmd.pre_exec(move || {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) < 0
            {
                return Err(io::Error::last_os_error());
            }
            for fd in &fds {
                unix::check(libc::fcntl(*fd, libc::F_SETFD, 0))?;
            }
            let mut empty = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            unix::check(libc::sigprocmask(
                libc::SIG_SETMASK,
                &empty,
                std::ptr::null_mut(),
            ))?;
            if matches!(session, HostSession::New) {
                unix::check(libc::setsid())?;
            }
            Ok(())
        });
    }
}

/// Encodes one protocol frame and writes it in full to the guest channel.
fn send(stream: &mut File, tag: u8, payload: &[u8]) -> io::Result<()> {
    agent_transport::write_frame(stream, &wire::encode(tag, payload)?)
}

/// Input to the proxy event loop from the control, signal, and I/O workers.
enum Event {
    Request(Request),
    Frame(ControlReply),
    Send(u8, Vec<u8>),
    Drained,
    StreamFault(&'static str, String),
    InputClosed(String),
    OutputClosed(String),
    CreateCallerClosed,
    Closed(io::Error),
}

/// Identifies the CLI connection or signal worker awaiting a request's completion.
enum Reply {
    Caller(UnixStream),
    Monitor(SyncSender<()>),
}

/// A lifecycle action paired with its private completion channel.
struct Request {
    action: Action,
    reply: Reply,
}

impl Request {
    /// Distinguishes a refused transition from failure after guest startup began.
    fn reject(self, message: &str) {
        match self.reply {
            Reply::Caller(mut sock) => {
                let _ = ipc::send(&mut sock, &json!({"rejected":true, "error":message}));
            }
            Reply::Monitor(done) => {
                let _ = done.send(());
            }
        }
    }

    /// Completes the request. A CLI caller receives its diagnostic, while the signal
    /// worker receives an acknowledgement that it may accept the next signal.
    fn answer(self, err: Option<String>) {
        match self.reply {
            Reply::Caller(mut stream) => {
                let value = err.map_or_else(|| json!({}), |msg| json!({"error":msg}));
                let _ = ipc::send(&mut stream, &value);
            }
            Reply::Monitor(done) => {
                let _ = done.send(());
            }
        }
    }
}

/// Reads a bounded-time CLI request and checks its instance token and operands.
fn read_action(sock: &mut UnixStream, token: &str) -> io::Result<Action> {
    sock.set_read_timeout(Some(Duration::from_secs(2)))?;
    sock.set_write_timeout(Some(Duration::from_secs(1)))?;
    let command: ipc::Command = serde_json::from_value(ipc::receive(sock)?)?;
    if command.token != token {
        return fail("container instance changed");
    }
    if let Action::Signal { signal } = command.action
        && !(0..=libc::SIGRTMAX()).contains(&signal)
    {
        return fail("invalid signal");
    }
    Ok(command.action)
}

/// Runs a blocking worker and reports its returned error to the proxy event loop.
fn worker<F>(events: &SyncSender<Event>, job: F)
where
    F: FnOnce(SyncSender<Event>) -> io::Result<()> + Send + 'static,
{
    let tx = events.clone();
    thread::spawn(move || {
        if let Err(e) = job(tx.clone()) {
            let _ = tx.send(Event::Closed(e));
        }
    });
}

/// Blocks catchable signals before spawning other workers and receives them on
/// a dedicated thread. It filters kernel-generated SIGCHLD for host helpers.
fn signals(events: &SyncSender<Event>) -> io::Result<()> {
    // SAFETY: sigset_t can start zeroed; sigfillset initializes the mask below.
    let mut mask: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: mask is writable, and pthread_sigmask copies it before returning.
    unsafe {
        // Linux directs synchronous processor faults to the faulting thread.
        // Catch external, process-directed deliveries in the sigwait thread.
        libc::sigfillset(&mut mask);
        libc::sigdelset(&mut mask, libc::SIGKILL);
        libc::sigdelset(&mut mask, libc::SIGSTOP);
        let err = libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
        if err != 0 {
            return Err(io::Error::from_raw_os_error(err));
        }
    }
    worker(events, move |tx| {
        loop {
            // SAFETY: sigwaitinfo initializes the live siginfo buffer on success.
            let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
            // SAFETY: mask and info remain valid for this blocking call.
            let n = unsafe { libc::sigwaitinfo(&mask, &mut info) };
            if n < 0 {
                let e = io::Error::last_os_error();
                if e.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(e);
            }
            // The bridge is our child. Its kernel SIGCHLD describes a host
            // helper and must not be delivered to the guest workload. An
            // explicit kill(proxy, SIGCHLD) from a monitor has si_code <= 0.
            if n == libc::SIGCHLD && info.si_code > 0 {
                continue;
            }
            let (done, ack) = mpsc::sync_channel(1);
            if tx
                .send(Event::Request(Request {
                    action: Action::Signal { signal: n },
                    reply: Reply::Monitor(done),
                }))
                .is_err()
                || ack.recv().is_err()
            {
                return Ok(());
            }
        }
    });
    Ok(())
}

/// Accepts control requests from peers with the proxy's effective UID and queues
/// those carrying the current instance token.
fn commands(listener: UnixListener, token: String, tx: &SyncSender<Event>) {
    worker(tx, move |tx| {
        for connection in listener.incoming() {
            let mut sock = match connection {
                Ok(sock) => sock,
                Err(_) => {
                    thread::sleep(Duration::from_millis(25));
                    continue;
                }
            };
            if unix::peer_uid(&sock).ok() != Some(unsafe { libc::geteuid() }) {
                continue;
            }
            match read_action(&mut sock, &token) {
                Ok(action) => {
                    if tx
                        .send(Event::Request(Request {
                            action,
                            reply: Reply::Caller(sock),
                        }))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(err) => {
                    let _ = ipc::send(&mut sock, &json!({"error":err.to_string()}));
                }
            }
        }
        Ok(())
    });
}

/// Decodes frames across socket reads until the consumer returns false. An EOF
/// before that point is a protocol error.
fn frames(
    mut stream: File,
    mut consume: impl FnMut(u8, Vec<u8>) -> io::Result<bool>,
) -> io::Result<()> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = match stream.read(&mut chunk) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                unix::readable(stream.as_raw_fd(), Duration::from_secs(30))?;
                continue;
            }
            result => result?,
        };
        if n == 0 {
            return fail("guest channel closed");
        }
        buf.extend_from_slice(&chunk[..n]);
        while let Some((tag, bytes)) = wire::decode(&mut buf)? {
            if !consume(tag, bytes)? {
                return Ok(());
            }
        }
    }
}

/// Connections consumed together when the guest announces READY.
#[derive(Clone, Copy, PartialEq)]
enum PreparationPhase {
    Mounts,
    HostHooks,
    Process,
}

struct Preparation {
    phase: PreparationPhase,
    since: Instant,
    caller: UnixStream,
    input: File,
}

/// Holds the control channel and the outstanding start and signal requests.
/// The event loop owns the mutable state record and records exit independently of I/O.
struct Session<'a> {
    node: &'a Container,
    record: ContainerRecord,
    attempt: Option<crate::workload_root::Attempt>,
    publication: Option<crate::workload_root::Publication>,
    log: std::fs::File,
    events: SyncSender<Event>,
    control: File,
    preparation: Option<Preparation>,
    terminal: bool,
    start: Option<Request>,
    signal: Option<Request>,
    queue: VecDeque<Request>,
    pidfile: Option<PathBuf>,
    explicit_size: bool,
    stdin_handle: File,
    stdin_closed: bool,
    control_error: Option<(Instant, String)>,
    drained: bool,
}

impl Session<'_> {
    /// A failed write can race a fully buffered EXIT. Let the control reader
    /// consume peer replies before declaring a transport failure.
    fn control_send(&mut self, tag: u8, data: &[u8]) {
        if self.control_error.is_none()
            && let Err(e) = send(&mut self.control, tag, data)
        {
            self.control_error = Some((Instant::now(), e.to_string()));
        }
    }

    /// Publishes a transport failure and wakes the creator and any waiting callers.
    fn fail_requests(&mut self, err: &io::Error) {
        let message = err.to_string();
        let mut log = &self.log;
        let _ = writeln!(log, "proxy: {message}");
        if self.record.wait_status.is_none() {
            self.record.status = ContainerStatus::Stopped;
            self.record.failure = Some(message.clone());
            let _ = self.node.save(&self.record);
        }
        if let Some(mut prep) = self.preparation.take() {
            let _ = ipc::send(&mut prep.caller, &json!({"error":message}));
        }
        for req in self.start.take().into_iter().chain(self.signal.take()) {
            req.answer(Some(message.clone()));
        }
        for req in self.queue.drain(..) {
            req.answer(Some(message.clone()));
        }
    }

    fn commit_create(&mut self) -> io::Result<()> {
        self.record.status = ContainerStatus::Created;
        self.node.save(&self.record)?;
        if let Some(path) = self.pidfile.as_ref() {
            crate::state::atomic_file(path, self.record.proxy.to_string().as_bytes())?;
        }
        if let Some(publication) = self.publication.take() {
            publication.publish()?;
        }
        Ok(())
    }

    /// Allows one start and one signal to await replies concurrently.
    /// Further signals wait for the pending signal reply, preserving delivery order.
    fn dispatch(&mut self) -> io::Result<()> {
        while let Some(req) = self.queue.pop_front() {
            let status = self.record.status;
            match req.action {
                Action::ContinueCreate
                    if self
                        .preparation
                        .as_ref()
                        .is_some_and(|p| p.phase == PreparationPhase::HostHooks) =>
                {
                    let prep = self.preparation.as_mut().unwrap();
                    prep.phase = PreparationPhase::Process;
                    prep.since = Instant::now();
                    self.control_send(wire::CONTINUE_CREATE, &[]);
                    req.answer(None);
                }
                Action::CommitCreate
                    if status == ContainerStatus::Creating && self.preparation.is_none() =>
                {
                    if let Err(err) = self.commit_create() {
                        req.answer(Some(err.to_string()));
                        return Err(err);
                    }
                    req.answer(None);
                }
                Action::Start if status == ContainerStatus::Created && self.start.is_none() => {
                    self.start = Some(req);
                    self.control_send(wire::START, &[]);
                }
                Action::Signal { signal }
                    if matches!(status, ContainerStatus::Created | ContainerStatus::Running) =>
                {
                    if self.signal.is_some() {
                        self.queue.push_front(req);
                        break;
                    }
                    self.signal = Some(req);
                    self.control_send(wire::SIGNAL, &signal.to_be_bytes());
                }
                _ => req.reject(&format!("invalid operation in state {status}")),
            }
        }
        Ok(())
    }

    /// Applies a guest lifecycle reply. A guest exit publishes stopped state and its
    /// raw wait status even while the output worker is still draining bytes.
    fn frame(&mut self, reply: ControlReply) -> io::Result<()> {
        match reply {
            ControlReply::MountsReady
                if self
                    .preparation
                    .as_ref()
                    .is_some_and(|p| p.phase == PreparationPhase::Mounts) =>
            {
                let prep = self.preparation.as_mut().unwrap();
                prep.phase = PreparationPhase::HostHooks;
                writeln!(
                    &self.log,
                    "{} guest agent MOUNTS_READY id={}",
                    crate::timestamp(),
                    self.record.id
                )?;
                ipc::send(&mut prep.caller, &json!({"phase":"mountsReady"}))?;
            }
            ControlReply::Ready
                if self
                    .preparation
                    .as_ref()
                    .is_some_and(|p| p.phase == PreparationPhase::Process) =>
            {
                writeln!(
                    &self.log,
                    "{} guest agent READY id={} proxy={}",
                    crate::timestamp(),
                    self.record.id,
                    std::process::id()
                )?;
                let mut prep = self.preparation.take().unwrap();
                ipc::send(&mut prep.caller, &json!({}))?;
                let mut stream = prep.input;
                if self.terminal {
                    streams::watch_size(&self.events, self.explicit_size);
                }
                let events = self.events.clone();
                thread::spawn(move || {
                    if let Err(err) = streams::forward_input(&mut stream) {
                        let _ = events.send(Event::StreamFault("stdin", err.to_string()));
                        if let Err(err) = send(&mut stream, wire::STDIN_EOF, &[]) {
                            let _ = events.send(Event::InputClosed(err.to_string()));
                        }
                    }
                });
            }
            ControlReply::Started if self.start.is_some() => {
                writeln!(
                    &self.log,
                    "{} guest agent STARTED id={}",
                    crate::timestamp(),
                    self.record.id
                )?;
                self.record.status = ContainerStatus::Running;
                self.node.save(&self.record)?;
                self.start.take().unwrap().answer(None);
            }
            ControlReply::Signalled if self.signal.is_some() => {
                self.signal.take().unwrap().answer(None);
            }
            ControlReply::SignalError(data) if self.signal.is_some() => {
                self.signal
                    .take()
                    .unwrap()
                    .answer(Some(String::from_utf8_lossy(&data).into_owned()));
            }
            ControlReply::StdinClosed => {
                self.stdin_closed = true;
                let null = std::fs::File::open("/dev/null")?;
                // SAFETY: the proxy owns stdin. Replacing it releases the upstream pipe reader.
                unix::check(unsafe { libc::dup2(null.as_raw_fd(), 0) })?;
                let _ = agent_transport::shutdown_write(&self.stdin_handle);
            }
            ControlReply::Error(data) => return fail(String::from_utf8_lossy(&data)),
            ControlReply::Exit(raw) if self.record.wait_status.is_none() => {
                self.record.status = ContainerStatus::Stopped;
                self.record.wait_status = Some(raw);
                if let Some(attempt) = &self.attempt
                    && let Err(err) = attempt.confirm(raw)
                {
                    let _ = writeln!(&self.log, "cannot confirm workflow writeback: {err}");
                }
                let _ = writeln!(
                    &self.log,
                    "{} guest agent EXIT id={} wait_status={raw}",
                    crate::timestamp(),
                    self.record.id
                );
                if let Err(err) = self.node.save(&self.record) {
                    let _ = writeln!(&self.log, "cannot persist guest exit: {err}");
                }
                for req in self.start.take().into_iter().chain(self.signal.take()) {
                    req.answer(Some("guest process exited".into()));
                }
            }
            _ => {
                return fail("unexpected agent control reply in this lifecycle state");
            }
        }
        Ok(())
    }

    /// Drives preparation, command replies and keepalive checks. Returns the guest
    /// wait status once output has drained or the output channel has closed.
    fn process(&mut self, rx: &Receiver<Event>) -> io::Result<i32> {
        let began = Instant::now();
        let mut last_poll = began;
        let mut last_ping = began;
        let mut seq = 0u32;
        let mut awaiting_pong = false;
        let mut io_error: Option<(Instant, String)> = None;

        loop {
            self.dispatch()?;
            if let Some(raw) = self.record.wait_status
                && self.drained
            {
                return Ok(raw);
            }

            // EXIT and final I/O travel over independent sockets. Let an
            // in-flight definitive guest result win over an I/O disconnect.
            if self.record.wait_status.is_none()
                && let Some((since, why)) = &io_error
                && since.elapsed() > Duration::from_secs(1)
            {
                return fail(format!("guest I/O channel closed: {why}"));
            }
            // A host SIGSTOP suspends the proxy itself. On resume give the
            // guest a fresh challenge instead of timing out an unobserved reply.
            if last_poll.elapsed() > Duration::from_secs(3) {
                awaiting_pong = false;
            }
            last_poll = Instant::now();

            if let Some(prep) = self
                .preparation
                .as_ref()
                .filter(|p| p.phase != PreparationPhase::HostHooks)
            {
                if prep.since.elapsed() > PREPARATION_TIMEOUT {
                    return fail("guest preparation timed out");
                }
            } else if self.record.wait_status.is_none() {
                if awaiting_pong
                    && self.control_error.is_none()
                    && last_ping.elapsed() > Duration::from_secs(12)
                {
                    return fail("guest keepalive timed out");
                }
                if !awaiting_pong && last_ping.elapsed() > Duration::from_secs(2) {
                    seq = seq.wrapping_add(1);
                    self.control_send(wire::PING, &seq.to_be_bytes());
                    awaiting_pong = true;
                    last_ping = Instant::now();
                }
            }

            let event = match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(ev) => ev,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if self.record.wait_status.is_none()
                        && let Some((since, why)) = &self.control_error
                        && since.elapsed() > Duration::from_secs(3)
                    {
                        return fail(format!("guest control channel closed: {why}"));
                    }
                    continue;
                }
                Err(err) => return Err(io::Error::other(err)),
            };
            match event {
                Event::Request(req)
                    if self.queue.len() >= 64 && matches!(req.reply, Reply::Caller(_)) =>
                {
                    req.answer(Some("guest control queue is full".into()))
                }
                Event::Request(req) => self.queue.push_back(req),
                Event::Closed(err) => return Err(err),
                Event::Drained => self.drained = true,
                Event::Send(tag, data) => self.control_send(tag, &data),

                Event::CreateCallerClosed if self.record.status == ContainerStatus::Creating => {
                    return fail("create caller disconnected before committing");
                }
                Event::CreateCallerClosed => (),
                Event::Frame(ControlReply::Pong(received)) => {
                    if received == seq {
                        awaiting_pong = false;
                    }
                }
                Event::Frame(reply) => {
                    if matches!(&reply, ControlReply::Ready | ControlReply::MountsReady) {
                        last_ping = Instant::now();
                    }
                    self.frame(reply)?;
                }
                Event::StreamFault("stdin", _) | Event::InputClosed(_) if self.stdin_closed => (),
                Event::StreamFault(stream, err) => {
                    let _ = writeln!(&self.log, "{stream}: {err}");
                    self.record.stream_errors.insert(stream.into(), err);
                    if let Err(err) = self.node.save(&self.record) {
                        let _ =
                            writeln!(&self.log, "cannot persist guest stream diagnostic: {err}");
                    }
                }
                Event::InputClosed(err) => {
                    let _ = writeln!(&self.log, "guest input channel: {err}");
                    io_error = Some((Instant::now(), err));
                }
                Event::OutputClosed(err) => {
                    let _ = writeln!(&self.log, "guest I/O channel: {err}");
                    io_error = Some((Instant::now(), err));
                    self.drained = true;
                }
            }
        }
    }
}

/// PID 1 can send its final diagnostic before the data connection exists.
/// Start the only control reader now and queue ordinary replies for the session.
fn read_control(control: File, events: &SyncSender<Event>) -> Receiver<String> {
    let (failure, errors) = mpsc::channel();
    worker(events, move |tx| {
        let result = frames(control, |tag, data| {
            let reply = ControlReply::decode(tag, data)?;
            if let ControlReply::Error(message) = &reply {
                let _ = failure.send(String::from_utf8_lossy(message).into_owned());
            }
            let more = !matches!(reply, ControlReply::Exit(_) | ControlReply::Error(_));
            tx.send(Event::Frame(reply)).map_err(io::Error::other)?;
            Ok(more)
        });
        if let Err(err) = &result {
            let _ = failure.send(err.to_string());
        }
        result
    });
    errors
}

/// Launches the bridge, passing the guest CID and two host ports.
fn start_bridge(
    events: &SyncSender<Event>,
    log: &std::fs::File,
    disk: &File,
    memory_bytes: u64,
    cgroup_path: &str,
) -> io::Result<(UnixListener, File, File, std::process::Child)> {
    let listener = UnixListener::bind("proxy.sock")?;
    let cid = agent_transport::guest_cid()?;
    let control = Listener::bind()?;
    let io = Listener::bind()?;
    // Cleanup must not race the helper publishing or attaching its key.
    // The helper releases its inherited lock after launching the carrier and returning to its original cgroup.
    let setup = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open("setup.lock")?;
    unix::check(unsafe { libc::flock(setup.as_raw_fd(), libc::LOCK_SH) })?;
    let mut cmd = sandbox();
    cmd.env("RUNKL_SETUP_FD", setup.as_raw_fd().to_string());
    cmd.arg("run")
        .arg(
            std::env::var_os("RUNKL_IMAGE")
                .unwrap_or_else(|| "/usr/libexec/runkl/asterinas.image".into()),
        )
        .arg(crate::workload_root::BOOT_INPUT)
        .arg(disk.as_raw_fd().to_string())
        .arg("instance")
        .arg(cid.to_string())
        .arg(control.port().to_string())
        .arg(io.port().to_string())
        .arg(std::process::id().to_string())
        .arg(memory_bytes.to_string())
        .arg(cgroup_path)
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .process_group(0);
    inherit(
        &mut cmd,
        vec![setup.as_raw_fd(), disk.as_raw_fd()],
        HostSession::Inherit,
    );
    let mut bridge = cmd.spawn()?;
    drop(setup);
    let deadline = Instant::now() + PREPARATION_TIMEOUT;
    let control = control.accept(cid, &mut bridge, deadline, ChannelKind::Control)?;
    let errors = read_control(control.try_clone()?, events);
    let io = io
        .accept(cid, &mut bridge, deadline, ChannelKind::Data(&errors))
        .inspect_err(|_| {
            let _ = agent_transport::shutdown_write(&control);
        })?;
    Ok((listener, control, io, bridge))
}

fn inherited_file(fd: RawFd) -> io::Result<File> {
    // SAFETY: Check that the descriptor is open and keep it out of future execs.
    unix::check(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) })?;
    // SAFETY: The CLI transferred exclusive ownership of each distinct descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Takes ownership of the bootstrap socket inherited from `create` and serves
/// one container in its instance directory. The bridge owns the sandbox connection.
/// A recorded guest wait status takes precedence over a subsequent transport error.
pub(crate) fn run(raw: RawFd, disk: RawFd, directory: Option<RawFd>) -> io::Result<i32> {
    // A monitor may expect signal termination; keep that wait status without
    // publishing a host core file containing proxy memory or guest I/O.
    unix::check(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) })?;
    unix::check(unsafe { libc::fcntl(raw, libc::F_SETFD, libc::FD_CLOEXEC) })?;
    let disk = inherited_file(disk)?;
    let directory = directory.map(inherited_file).transpose()?;
    // The CLI passed sole ownership of this open bootstrap descriptor.
    let mut bootstrap = unsafe { UnixStream::from_raw_fd(raw) };
    let (tx, rx) = mpsc::sync_channel(64);
    signals(&tx)?;
    let node = Container::open(Path::new("."))?;
    let boot = ipc::receive(&mut bootstrap)?;
    let pidfile = serde_json::from_value(boot["pidfile"].clone())?;
    let memory_bytes = boot["memoryBytes"]
        .as_u64()
        .ok_or_else(|| io::Error::other("missing sandbox memory grant"))?;

    let mut lease = bootstrap.try_clone()?;
    worker(&tx, move |tx| {
        // The caller holds this connection until it has committed 'created'.
        // In particular, a caller killed inside a create hook cannot leave the
        // guest prepared forever with a permanent 'creating' record.
        let mut byte = [0u8; 1];
        if lease.read(&mut byte)? != 0 {
            return fail("unexpected create message");
        }
        tx.send(Event::CreateCallerClosed).map_err(io::Error::other)
    });

    let record = node.record()?;
    let cfg = node.config()?;
    let attempt = crate::workload_root::Attempt::open(&record.id, &cfg)?;
    let explicit_size = !cfg["process"]["consoleSize"].is_null();
    let terminal = cfg["process"]["terminal"].as_bool().unwrap_or(false);
    let log = OpenOptions::new()
        .append(true)
        .create(true)
        .open("sandbox.log")?;

    let (listener, control, io, mut bridge) = match start_bridge(
        &tx,
        &log,
        &disk,
        memory_bytes,
        cfg["linux"]["cgroupsPath"].as_str().unwrap_or(""),
    ) {
        Ok(val) => val,
        Err(e) => {
            let _ = ipc::send(&mut bootstrap, &json!({"error":e.to_string()}));
            return Err(e);
        }
    };
    commands(listener, record.instance.clone(), &tx);
    streams::outputs(io.try_clone()?, &tx);

    let mut session = Session {
        node: &node,
        record,
        attempt,
        publication: directory.map(|directory| crate::workload_root::Publication {
            directory,
            file: disk,
        }),
        log: log.try_clone()?,
        events: tx.clone(),
        control,
        stdin_handle: io.try_clone()?,
        preparation: Some(Preparation {
            phase: if boot["createHooks"] == true {
                PreparationPhase::Mounts
            } else {
                PreparationPhase::Process
            },
            since: Instant::now(),
            caller: bootstrap,
            input: io,
        }),
        terminal,
        start: None,
        signal: None,
        queue: VecDeque::new(),
        pidfile,
        explicit_size,
        stdin_closed: false,
        control_error: None,
        drained: false,
    };

    let result = session.process(&rx);
    if let Err(err) = &result {
        session.fail_requests(err);
    }
    // Acknowledge the final diagnostic or the pair of EXIT and OUTPUT_EOF.
    // Detaching Vsock before consumption would reset unread pipe data.
    let _ = agent_transport::shutdown_write(&session.control);
    let known_exit = session.record.wait_status;
    drop(session);
    // A normal exit report is definitive even if the I/O channel subsequently
    // fails. The bridge holds a pidfd and stops the sandbox when this proxy exits.
    let _ = bridge.try_wait();
    if let Some(raw) = known_exit {
        return Ok(raw);
    }
    result
}

/// Terminates the host proxy with the guest's exit code or terminating signal,
/// so its parent can collect the result with `waitpid`.
pub(crate) fn finish(raw: i32) -> ! {
    if libc::WIFSIGNALED(raw) {
        let sig = libc::WTERMSIG(raw);
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            let mut mask = std::mem::zeroed();
            libc::sigemptyset(&mut mask);
            libc::sigaddset(&mut mask, sig);
            libc::pthread_sigmask(libc::SIG_UNBLOCK, &mask, std::ptr::null_mut());
            libc::raise(sig);
        }
        std::process::exit(128 + sig);
    }
    std::process::exit(libc::WEXITSTATUS(raw))
}
