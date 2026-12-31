// SPDX-License-Identifier: MPL-2.0

//! PID 1 inside an Asterinas kernelet.
//! The agent prepares the workload and reports its readiness, start result and wait status to the
//! host PID proxy.
//! Control messages and workload streams use separate Vsock streams so blocked output can be
//! drained independently of a signal or shutdown request.

mod agent_transport;
mod console_mount;
mod filesystem;
mod namespaces;
mod spec;
mod workload;
mod workload_root;

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{fs::OpenOptionsExt, net::UnixStream, process::CommandExt},
    },
    thread,
    time::Duration,
};

use runkl_protocol::{self as wire, ControlReply, ControlRequest, InputRequest, OutputStream};

/// Captures errno immediately if a guest syscall returned a negative result.
fn check(ret: i32) -> io::Result<i32> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Ignores broken-pipe signals in PID 1 and powers off the kernelet when supervision ends.
fn main() {
    if std::process::id() != 1 {
        eprintln!("runkl-agent: guest agent must run as PID 1");
        std::process::exit(1);
    }
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    if let Err(e) = run() {
        eprintln!("runkl-agent: {e}");
    }
    // The PID 1 exit path also shuts down a kernelet if reboot is unavailable.
    unsafe {
        libc::reboot(libc::RB_POWER_OFF);
    }
}

/// Opens the host channels before entering the workload root.
/// Allocates a terminal inside the configured devpts mount when one exists.
/// Once connected, let the proxy consume any setup error before powering down.
fn run() -> io::Result<()> {
    filesystem::mount("devtmpfs", "/dev", "devtmpfs", 0, "")?;
    let mut control = Channel::new(agent_transport::connect("RUNKL_CONTROL_PORT")?);
    let result = (|| {
        // SAFETY: This option takes a scalar flag, and all unused arguments are zero.
        check(unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) })?;
        let io_channel = Channel::new(agent_transport::connect("RUNKL_IO_PORT")?);
        let spec = spec::load()?;
        let mut namespaces = namespaces::Namespaces::unshare(spec.namespace_flags)?;
        prepare_mounts(&spec, &mut control)?;
        let streams = if spec.terminal {
            Streams::pty(spec.uid, spec.console_size)?
        } else {
            Streams::pipes()?
        };
        namespaces.save_workload_root()?;
        supervise(&spec, namespaces, &mut control, io_channel, streams)
    })();

    if let Err(ref e) = result {
        let message = e.to_string();
        control.queue(
            wire::ERROR,
            &message.as_bytes()[..message.len().min(wire::MAX_PAYLOAD)],
        )?;
        control.await_shutdown();
    }
    result
}

/// Prepares the mount tree and, when host creation hooks are configured, pauses outside the workload root.
fn prepare_mounts(spec: &spec::Spec, control: &mut Channel) -> io::Result<()> {
    if !spec.wait_for_create_hooks {
        return filesystem::prepare_root(spec);
    }
    let (pid, diagnostic) = spawn_mount_helper(spec)?;
    wait_for_mount_helper(pid, diagnostic, control)?;
    control.queue(wire::MOUNTS_READY, &[])?;
    while !creation_may_continue(control, MountStage::WaitingForHooks)? {
        thread::sleep(Duration::from_millis(2));
    }
    filesystem::enter_root()
}

/// Forks a helper whose mounts persist in the namespace shared with PID 1.
fn spawn_mount_helper(spec: &spec::Spec) -> io::Result<(i32, File)> {
    // The helper inherits PID 1's mount and UTS namespaces. Its chroot
    // confines filesystem setup without changing PID 1's own root directory.
    let (diagnostic, mut writer) = pipe()?;
    // SAFETY: PID 1 is single-threaded; the child gets its own file table and filesystem root.
    let helper = check(unsafe { libc::fork() })?;
    if helper == 0 {
        drop(diagnostic);
        let code = match filesystem::prepare_root(spec) {
            Ok(()) => 0,
            Err(error) => {
                let message = error.to_string();
                // PID 1 drains this pipe after waitpid. 512 bytes fit even in a
                // pipe with the minimum POSIX PIPE_BUF, so reporting cannot block.
                const MAX_MOUNT_ERROR: usize = 512;
                let _ = writer.write_all(&message.as_bytes()[..message.len().min(MAX_MOUNT_ERROR)]);
                1
            }
        };
        // SAFETY: the forked helper has finished and must exit without running PID 1 destructors.
        unsafe { libc::_exit(code) }
    }
    drop(writer);
    Ok((helper, diagnostic))
}

/// Reaps the mount helper while servicing host keepalives and aborts setup on disconnection.
fn wait_for_mount_helper(
    helper: i32,
    mut diagnostic: File,
    control: &mut Channel,
) -> io::Result<()> {
    let status = loop {
        let mut status = 0;
        // SAFETY: status is writable and helper is our unreaped child.
        match check(unsafe { libc::waitpid(helper, &mut status, libc::WNOHANG) }) {
            Ok(0) => (),
            Ok(_) => break status,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        if let Err(e) = creation_may_continue(control, MountStage::Preparing) {
            // An aborted host create must also stop the mount helper.
            // SAFETY: waitpid just reported this child alive and PID 1 is its sole reaper.
            unsafe {
                libc::kill(helper, libc::SIGKILL);
            }
            loop {
                // SAFETY: this wait discards the child's status.
                let reap = check(unsafe { libc::waitpid(helper, std::ptr::null_mut(), 0) });
                if !reap.is_err_and(|err| err.kind() == io::ErrorKind::Interrupted) {
                    break;
                }
            }
            return Err(e);
        }
        thread::sleep(Duration::from_millis(2));
    };

    if status != 0 {
        let mut bytes = Vec::new();
        diagnostic.read_to_end(&mut bytes)?;
        let error = String::from_utf8_lossy(&bytes).into_owned();
        return Err(io::Error::other(if error.is_empty() {
            "mount helper terminated".into()
        } else {
            error
        }));
    }
    Ok(())
}

/// PID 1 may accept a continuation only after publishing the completed namespace mount tree.
#[derive(Clone, Copy)]
enum MountStage {
    Preparing,
    WaitingForHooks,
}

/// Handles keepalives during creation and returns true for a continuation at the hook boundary.
fn creation_may_continue(control: &mut Channel, stage: MountStage) -> io::Result<bool> {
    control.flush()?;
    if control.outgoing.len() >= wire::MAX_PAYLOAD {
        return Ok(false);
    }
    let Some((tag, data)) = control.receive()? else {
        return Ok(false);
    };
    match ControlRequest::decode(tag, &data)? {
        ControlRequest::Ping(sequence) => {
            control.queue(wire::PONG, &sequence.to_be_bytes())?;
            Ok(false)
        }
        ControlRequest::ContinueCreate if matches!(stage, MountStage::WaitingForHooks) => Ok(true),
        _ => Err(spec::invalid(
            "unexpected control request during guest mount setup",
        )),
    }
}

/// PID 1's open transport endpoint and its partially read and written frames.
struct Channel {
    file: File,
    received: Vec<u8>,
    outgoing: Vec<u8>,
    progressed: bool,
}

impl Channel {
    fn new(file: File) -> Self {
        Self {
            file,
            received: Vec::new(),
            outgoing: Vec::new(),
            progressed: false,
        }
    }

    /// The proxy shuts down its write side after consuming the final frames.
    /// A suspended proxy can resume.
    /// If it dies, the endovisor observes its pidfd.
    fn await_shutdown(&mut self) {
        const RETRY_INTERVAL: Duration = Duration::from_millis(2);
        let mut pending = [0; 4096];
        loop {
            if let Err(err) = self.flush() {
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            match self.file.read(&mut pending) {
                Ok(0) => return,
                Ok(_) => continue,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(RETRY_INTERVAL)
                }
                Err(_) => return,
            }
        }
    }

    /// Appends one encoded frame for a later flush.
    /// Encoding rejects oversized payloads.
    fn queue(&mut self, tag: u8, payload: &[u8]) -> io::Result<()> {
        wire::encode_into(&mut self.outgoing, tag, payload)
    }

    /// Attempts one write, retaining any unsent bytes for the next supervisor iteration.
    fn flush(&mut self) -> io::Result<()> {
        if !self.outgoing.is_empty() {
            match self.file.write(&self.outgoing) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.progressed = true;
                    self.outgoing.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Returns the next complete frame, reading at most once from the device.
    /// A partial frame or a would-block result yields `None`.
    /// A closed peer yields an error.
    fn receive(&mut self) -> io::Result<Option<(u8, Vec<u8>)>> {
        if let Some(msg) = wire::decode(&mut self.received)? {
            return Ok(Some(msg));
        }
        let mut buf = [0; 4096];
        match self.file.read(&mut buf) {
            Ok(0) => Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => {
                self.progressed = true;
                self.received.extend_from_slice(&buf[..n]);
                wire::decode(&mut self.received)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }
}

/// Creates a pipe and returns owned read and write ends that close on exec.
fn pipe() -> io::Result<(File, File)> {
    let mut fds = [0; 2];
    // SAFETY: fds is writable for both descriptors returned by pipe2.
    check(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) })?;
    // SAFETY: Successful pipe2 returned two distinct descriptors, each transferred once.
    Ok(unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) })
}

/// Enables nonblocking I/O on the open file description while preserving its other flags.
fn nonblock(file: &File) -> io::Result<()> {
    let fd = file.as_raw_fd();
    let flags = check(unsafe { libc::fcntl(fd, libc::F_GETFL) })?;
    check(unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) })?;
    Ok(())
}

/// The child's stdin, stdout and stderr plus PID 1's ends of the same pipes or PTY.
/// The supervisor takes each of its endpoints out of its slot when the stream closes.
struct Streams {
    child: [File; 3],
    input: Option<File>,
    outputs: [Option<File>; 2],
    terminal: bool,
}

impl Streams {
    /// Allocates a PTY on the mounted devpts and assigns the slave to the workload UID.
    fn pty(uid: u32, size: Option<[u16; 2]>) -> io::Result<Self> {
        /// Opens one end without assigning the terminal to the agent.
        fn open_pty(path: &str) -> io::Result<File> {
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NOCTTY)
                .open(path)
        }

        let master = open_pty("/dev/pts/ptmx")?;
        let mut num = 0u32;
        // SAFETY: TIOCGPTN writes a u32 into num while the master is open.
        check(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCGPTN, &mut num) })?;
        // SAFETY: TIOCSPTLCK reads the supplied i32 for the duration of the call.
        check(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSPTLCK, &0i32) })?;
        let slave_path = format!("/dev/pts/{num}");
        let slave = open_pty(&slave_path)?;
        if let Some([rows, cols]) = size {
            set_winsize(&master, [rows, cols, 0, 0])?;
        }
        if uid == u32::MAX {
            return Err(spec::invalid("invalid PTY owner"));
        }
        check(unsafe { libc::fchown(slave.as_raw_fd(), uid, u32::MAX) })?;
        filesystem::mount(&slave_path, "/dev/console", "", libc::MS_BIND, "")?;
        Self {
            child: [slave.try_clone()?, slave.try_clone()?, slave],
            input: Some(master.try_clone()?),
            outputs: [Some(master), None],
            terminal: true,
        }
        .nonblocking()
    }

    /// Gives the child a separate pipe for each of stdin, stdout and stderr.
    fn pipes() -> io::Result<Self> {
        let (stdin, input) = pipe()?;
        let (stdout, out) = pipe()?;
        let (stderr, err) = pipe()?;
        Self {
            child: [stdin, out, err],
            input: Some(input),
            outputs: [Some(stdout), Some(stderr)],
            terminal: false,
        }
        .nonblocking()
    }

    /// Enables nonblocking I/O only on the supervisor's endpoints.
    fn nonblocking(self) -> io::Result<Self> {
        nonblock(self.input.as_ref().unwrap())?;
        for file in self.outputs.iter().flatten() {
            nonblock(file)?;
        }
        Ok(self)
    }
}

/// Prepares the new session and credentials, reports readiness and waits for START.
/// Successful exec closes the private gate.
/// On setup or exec failure the child attempts to send the error through that gate and exits with
/// status 127.
fn child(mut gate: File, files: [File; 3], spec: &spec::Spec) -> ! {
    let result = (|| -> io::Result<()> {
        check(unsafe { libc::setsid() })?;
        if spec.terminal {
            // SAFETY: TIOCSCTTY takes a scalar flag and the live PTY slave descriptor.
            check(unsafe { libc::ioctl(files[0].as_raw_fd(), libc::TIOCSCTTY, 0) })?;
        }
        for (i, file) in files.into_iter().enumerate() {
            // SAFETY: The source descriptor remains open and the three destinations are the standard streams.
            check(unsafe { libc::dup2(file.as_raw_fd(), i as i32) })?;
        }
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
        workload::attributes(spec)?;
        gate.write_all(&wire::encode(wire::READY, &[])?)?;
        let mut start = [0];
        gate.read_exact(&mut start)?;
        if start[0] != wire::START {
            return Err(spec::invalid("invalid start gate"));
        }
        let mut command = workload::program(spec)?;
        // A child killed while waiting for START also closes the gate.
        // Acknowledge receipt before exec so PID 1 can reject that early EOF.
        gate.write_all(&wire::encode(wire::STARTED, &[])?)?;
        Err(command.exec())
    })();

    if let Err(e) = result {
        let msg = e.to_string();
        if let Ok(frame) = wire::encode(
            wire::ERROR,
            &msg.as_bytes()[..msg.len().min(wire::MAX_PAYLOAD)],
        ) {
            let _ = gate.write_all(&frame);
        }
    }
    // SAFETY: the workload child reports failure before terminating without unwinding into PID 1.
    unsafe { libc::_exit(127) }
}

/// Each pipe has independent output credit from its host sink.
struct Output {
    file: Option<File>,
    stream: OutputStream,
    shared_pty: bool,
    waiting_ack: bool,
    discard: bool,
}

impl Output {
    /// Starts with credit for one frame, including when the workload is still at the gate.
    fn new(file: Option<File>, stream: OutputStream, shared_pty: bool) -> Self {
        Self {
            file,
            stream,
            shared_pty,
            waiting_ack: false,
            discard: false,
        }
    }

    /// Closes a pipe when its host sink closes, making subsequent workload writes see EPIPE.
    /// A PTY also carries stdin, so drain its output until the slave closes.
    fn close_sink(&mut self) {
        self.waiting_ack = false;
        self.discard = true;
        if !self.shared_pty {
            self.file.take();
        }
    }

    /// Sends at most one chunk per credit and notifies the host when this stream ends.
    fn pump(&mut self, channel: &mut Channel, workload_exited: bool) -> io::Result<()> {
        let Some(source) = self.file.as_mut() else {
            return Ok(());
        };
        if self.waiting_ack {
            return Ok(());
        }

        let mut buf = [0; wire::MAX_PAYLOAD];
        match source.read(&mut buf) {
            Ok(0) if self.shared_pty && !workload_exited => return Ok(()),
            Ok(0) => (),
            // A PTY master reports EIO after the slave closes.
            Err(e)
                if e.raw_os_error() == Some(libc::EIO) && self.shared_pty && !workload_exited =>
            {
                // The workload can reopen /dev/console after closing all slave descriptors.
                return Ok(());
            }
            Err(e) if e.raw_os_error() == Some(libc::EIO) && self.shared_pty => (),
            Ok(n) => {
                if !self.discard {
                    channel.queue(self.stream.tag(), &buf[..n])?;
                    self.waiting_ack = true;
                }
                channel.progressed = true;
                return Ok(());
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(e),
        }

        self.file.take();
        if !self.discard {
            channel.queue(self.stream.eof_tag(), &[])?;
        }
        Ok(())
    }
}

/// Sets rows, columns and pixel dimensions on the guest PTY.
fn set_winsize(master: &File, [ws_row, ws_col, ws_xpixel, ws_ypixel]: [u16; 4]) -> io::Result<()> {
    let size = libc::winsize {
        ws_row,
        ws_col,
        ws_xpixel,
        ws_ypixel,
    };
    // SAFETY: TIOCSWINSZ reads one initialized winsize from the supplied address.
    check(unsafe { libc::ioctl(master.as_raw_fd(), libc::TIOCSWINSZ, &size) })?;
    Ok(())
}

/// PID 1's optional stdin writer, partial write and host EOF state.
struct Stdin {
    file: Option<File>,
    pending: Vec<u8>,
    eof: bool,
}

impl Stdin {
    /// Closes a pipe writer or releases a canonical PTY reader while retaining the master for output.
    fn close(&mut self, terminal: bool) -> io::Result<()> {
        if self.eof {
            return Ok(());
        }
        self.eof = true;
        if !terminal {
            self.file.take();
            return Ok(());
        }
        let Some(master) = &self.file else {
            return Ok(());
        };
        let mut attr = std::mem::MaybeUninit::uninit();
        // SAFETY: tcgetattr initializes one termios in the supplied storage on success.
        check(unsafe { libc::tcgetattr(master.as_raw_fd(), attr.as_mut_ptr()) })?;
        let attr = unsafe { attr.assume_init() };
        let eof = attr.c_cc[libc::VEOF];
        if attr.c_lflag & libc::ICANON != 0 && eof != 0 {
            // The first VEOF releases an unterminated line and the second ends the next read.
            self.pending.extend([eof; 2]);
        }
        Ok(())
    }
}

/// Receives at most one input frame and advances one nonblocking write to the workload.
fn pump_stdin(stdin: &mut Stdin, io_channel: &mut Channel, terminal: bool) -> io::Result<()> {
    if !terminal && let Some(writer) = &stdin.file {
        let mut entry = libc::pollfd {
            fd: writer.as_raw_fd(),
            events: 0,
            revents: 0,
        };
        // SAFETY: entry is one initialized pollfd, borrowed until poll returns.
        let result = check(unsafe { libc::poll(&mut entry, 1, 0) });
        if let Err(error) = result
            && error.kind() != io::ErrorKind::Interrupted
        {
            return Err(error);
        }
        if entry.revents & (libc::POLLHUP | libc::POLLERR) != 0 {
            stdin.file.take();
        }
    }
    // The proxy may half-close its socket once the guest stops accepting input.
    // Output still needs this connection and is drained by the supervisor.
    if stdin.file.is_none() {
        stdin.pending.clear();
        return Ok(());
    }

    if !stdin.eof
        && stdin.pending.is_empty()
        && let Some((tag, bytes)) = io_channel.receive()?
    {
        match InputRequest::decode(tag, bytes)? {
            InputRequest::Data(bytes) if !stdin.eof => stdin.pending = bytes,
            InputRequest::Eof => stdin.close(terminal)?,
            InputRequest::Data(_) => return Err(spec::invalid("input after stdin EOF")),
        }
    }

    if !stdin.pending.is_empty() {
        if let Some(file) = stdin.file.as_mut() {
            match file.write(&stdin.pending) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    stdin.pending.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                Err(e) if terminal && e.raw_os_error() == Some(libc::EIO) => (),
                Err(e) if matches!(e.raw_os_error(), Some(libc::EPIPE | libc::EIO)) => {
                    stdin.file.take();
                }
                Err(e) => return Err(e),
            }
        } else {
            stdin.pending.clear();
        }
    }
    Ok(())
}

/// Starts a hook worker and retains its PID and error pipe for the supervisor.
fn spawn_hooks(
    namespaces: &mut namespaces::Namespaces,
    spec: &spec::Spec,
    pid: i32,
) -> io::Result<(i32, File)> {
    let (read, mut write) = pipe()?;
    // SAFETY: The agent is single-threaded; the child owns a copy of the descriptor table.
    let runner = check(unsafe { libc::fork() })?;
    if runner == 0 {
        drop(read);
        let code = match std::mem::take(namespaces)
            .enter_workload()
            .and_then(|()| workload::credentials(spec))
            .and_then(|()| {
                // SAFETY: This option takes a scalar flag, and all unused arguments are zero.
                check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) }).map(|_| ())
            })
            .and_then(|()| workload::run_hooks(spec, pid))
        {
            Ok(()) => 0,
            Err(e) => {
                let msg = e.to_string();
                let _ = write.write_all(&msg.as_bytes()[..msg.len().min(512)]);
                1
            }
        };
        // SAFETY: the forked hook worker has completed and must not return into the supervisor.
        unsafe { libc::_exit(code) }
    }
    drop(write);
    Ok((runner, read))
}

/// The guest child may exec only after readiness and successful start hooks.
enum GateState {
    Preparing,
    Ready,
    RunningHooks { worker: i32, errors: File },
    Released,
    Executing,
    Failed,
    Closed,
}

/// PID 1's end of the socket that closes on workload exec.
struct StartGate {
    socket: File,
    input: Vec<u8>,
    state: GateState,
}

impl StartGate {
    /// Processes a child message or the close-on-exec notification.
    fn poll(&mut self, control: &mut Channel) -> io::Result<()> {
        if matches!(self.state, GateState::Closed) {
            return Ok(());
        }

        let mut bytes = [0; 512];
        match self.socket.read(&mut bytes) {
            Ok(0) => {
                if !self.input.is_empty() {
                    return Err(spec::invalid("truncated child message"));
                }
                // An exec error arrives before EOF. A fatal signal after the
                // acknowledgement is indistinguishable from immediate exit.
                if matches!(self.state, GateState::Executing) {
                    control.queue(wire::STARTED, &[])?;
                }
                self.state = GateState::Closed;
            }
            Ok(n) => {
                self.input.extend_from_slice(&bytes[..n]);
                while let Some((tag, payload)) = wire::decode(&mut self.input)? {
                    match ControlReply::decode(tag, payload)? {
                        ControlReply::Ready if matches!(self.state, GateState::Preparing) => {
                            self.state = GateState::Ready;
                            control.queue(wire::READY, &[])?;
                        }
                        ControlReply::Started if matches!(self.state, GateState::Released) => {
                            self.state = GateState::Executing;
                        }
                        ControlReply::Error(payload) => {
                            self.state = GateState::Failed;
                            control.queue(wire::ERROR, &payload)?;
                        }
                        _ => return Err(spec::invalid("unexpected child message")),
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Accepts a host start request when the workload is ready.
    fn start(
        &mut self,
        spec: &spec::Spec,
        namespaces: &mut namespaces::Namespaces,
        pid: i32,
        control: &mut Channel,
    ) -> io::Result<()> {
        if spec.args.is_empty() {
            return control.queue(wire::ERROR, b"no configured process");
        }
        if !matches!(self.state, GateState::Ready) {
            return control.queue(wire::ERROR, b"invalid workload state");
        }
        if spec.hooks.is_empty() {
            return self.release();
        }
        let (worker, errors) = spawn_hooks(namespaces, spec, pid)?;
        self.state = GateState::RunningHooks { worker, errors };
        Ok(())
    }

    /// Releases an existing child.
    /// PID 1 obtains a child’s exit status from waitpid if it already exited.
    fn release(&mut self) -> io::Result<()> {
        match self.socket.write_all(&[wire::START]) {
            Ok(()) => self.state = GateState::Released,
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => self.state = GateState::Failed,
            Err(e) => return Err(e),
        }
        Ok(())
    }

    /// Releases the workload after successful hooks or reports and terminates it after failure.
    fn reaped(&mut self, waited: i32, raw: i32, pid: i32, control: &mut Channel) -> io::Result<()> {
        let GateState::RunningHooks { worker, errors } = &mut self.state else {
            return Ok(());
        };
        if waited != *worker {
            return Ok(());
        }
        if raw == 0 {
            return self.release();
        }
        let mut message = Vec::new();
        errors.read_to_end(&mut message)?;
        if message.is_empty() {
            message.extend_from_slice(b"startContainer hook terminated");
        }
        self.state = GateState::Failed;
        control.queue(wire::ERROR, &message)?;
        // SAFETY: pid identifies the supervisor's unreaped workload child.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
        Ok(())
    }
}

/// Run the final flush in a child so PID 1 can still respond to keepalives.
/// The worker inherits the pinned root even after PID 1 restores its namespace.
fn spawn_sync(root: &File) -> io::Result<i32> {
    // SAFETY: PID 1 is single-threaded. The child only syncs the inherited fd and exits.
    let worker = check(unsafe { libc::fork() })?;
    if worker == 0 {
        // SAFETY: the open file pins the workload mount through the call.
        let result = check(unsafe { libc::syncfs(root.as_raw_fd()) });
        let code = match result {
            Ok(_) => 0,
            Err(err) => err.raw_os_error().unwrap_or(libc::EIO),
        };
        // SAFETY: the worker must not return into the supervisor.
        unsafe { libc::_exit(code) }
    }
    Ok(worker)
}

/// Keep the workload result until all descendants have closed their files
/// and the sync worker has confirmed writeback.
enum Shutdown {
    Running,
    Draining { status: i32 },
    Syncing { status: i32, worker: i32 },
    Reported,
}

impl Shutdown {
    fn exited(&self) -> bool {
        !matches!(self, Self::Running)
    }

    fn reap(
        &mut self,
        pid: i32,
        root: &File,
        gate: &mut StartGate,
        control: &mut Channel,
    ) -> io::Result<()> {
        while !matches!(self, Self::Reported) {
            let mut raw = 0;
            // SAFETY: raw is writable status storage for one child.
            let waited = unsafe { libc::waitpid(-1, &mut raw, libc::WNOHANG) };
            if waited < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // Only ECHILD proves the last close of an unlinked file has run.
                if err.raw_os_error() != Some(libc::ECHILD) {
                    return Err(err);
                }
                if let Self::Draining { status } = *self {
                    if matches!(gate.state, GateState::Closed) {
                        *self = Self::Syncing {
                            status,
                            worker: spawn_sync(root)?,
                        };
                    }
                    return Ok(());
                }
                return Err(err);
            }
            if waited == 0 {
                if matches!(self, Self::Draining { .. }) {
                    // Descendants may have forked while their parents were exiting.
                    // SAFETY: PID 1 owns all remaining processes in this sandbox.
                    check(unsafe { libc::kill(-1, libc::SIGKILL) })?;
                }
                return Ok(());
            }
            match *self {
                Self::Running => {
                    gate.reaped(waited, raw, pid, control)?;
                    if waited == pid {
                        *self = Self::Draining { status: raw };
                    }
                }
                Self::Draining { .. } => (),
                Self::Syncing { status, worker } => {
                    if worker != waited || !libc::WIFEXITED(raw) {
                        return Err(io::Error::other("workload sync worker terminated"));
                    }
                    let errno = libc::WEXITSTATUS(raw);
                    if errno != 0 {
                        return Err(io::Error::other(format!(
                            "workload sync failed: {}",
                            io::Error::from_raw_os_error(errno)
                        )));
                    }
                    control.queue(wire::EXIT, &status.to_be_bytes())?;
                    *self = Self::Reported;
                }
                Self::Reported => unreachable!(),
            }
        }
        Ok(())
    }
}

/// Forks the workload and restores a saved view if the guest unshared namespaces.
/// PID 1 services host commands while a separate child runs start hooks.
/// It releases the workload after the hooks succeed and reports any exec error before exit.
///
/// PID 1 reaps the remaining descendants and waits for the sync worker before queuing EXIT.
/// It continues to answer control requests and drain output until the final frames are sent.
/// Both outbound queues must be empty before shutdown.
fn supervise(
    spec: &spec::Spec,
    mut namespaces: namespaces::Namespaces,
    control: &mut Channel,
    mut io_channel: Channel,
    streams: Streams,
) -> io::Result<()> {
    let Streams {
        child: child_files,
        input,
        outputs,
        terminal,
    } = streams;
    // Keep the workload filesystem reachable after PID 1 restores its original namespace.
    let root = File::open("/")?;
    let (gate, child_gate) = UnixStream::pair()?;
    // These byte streams use ordinary read/write, including the child's
    // close-on-exec notification on the private gate.
    let gate = File::from(std::os::fd::OwnedFd::from(gate));
    let child_gate = File::from(std::os::fd::OwnedFd::from(child_gate));
    // SAFETY: The agent is single-threaded; the child owns a copy of the descriptor table.
    let pid = check(unsafe { libc::fork() })?;
    if pid == 0 {
        drop(gate);
        drop(input);
        drop(outputs);
        drop(namespaces);
        drop(io_channel);
        drop(root);
        // The control socket is close-on-exec. Close it before running child setup too.
        // SAFETY: The child never returns to the supervisor or drops its borrowed Channel.
        unsafe {
            libc::close(control.file.as_raw_fd());
        }
        child(child_gate, child_files, spec)
    }

    let [stdout, stderr] = outputs;
    let mut stdout = Output::new(stdout, OutputStream::Stdout, terminal);
    let mut stderr = Output::new(stderr, OutputStream::Stderr, false);
    namespaces.restore_agent()?;
    drop(child_gate);
    drop(child_files);
    nonblock(&gate)?;
    let mut gate = StartGate {
        socket: gate,
        state: GateState::Preparing,
        input: Vec::new(),
    };

    let mut shutdown = Shutdown::Running;
    let mut eof_sent = false;
    let mut stdin = Stdin {
        file: input,
        pending: Vec::new(),
        eof: false,
    };

    loop {
        gate.poll(control)?;
        if control.outgoing.len() < wire::MAX_PAYLOAD
            && let Some((tag, payload)) = control.receive()?
        {
            match ControlRequest::decode(tag, &payload)? {
                ControlRequest::Start => gate.start(spec, &mut namespaces, pid, control)?,
                ControlRequest::ContinueCreate => {
                    return Err(spec::invalid("guest creation already continued"));
                }
                ControlRequest::Signal(sig) => {
                    let result = if shutdown.exited() {
                        Err(io::Error::from_raw_os_error(libc::ESRCH))
                    } else {
                        check(unsafe { libc::kill(pid, sig) })
                    };
                    match result {
                        Ok(_) => control.queue(wire::SIGNALLED, &[])?,
                        Err(e) => control.queue(wire::SIGNAL_ERROR, e.to_string().as_bytes())?,
                    }
                }
                ControlRequest::Resize(dimensions) => {
                    if terminal && let Some(master) = stdin.file.as_ref() {
                        set_winsize(master, dimensions)?;
                    }
                }
                ControlRequest::CloseOutput(OutputStream::Stdout) => stdout.close_sink(),
                ControlRequest::CloseOutput(OutputStream::Stderr) => stderr.close_sink(),
                ControlRequest::OutputAck(OutputStream::Stdout) => stdout.waiting_ack = false,
                ControlRequest::OutputAck(OutputStream::Stderr) => stderr.waiting_ack = false,
                ControlRequest::Ping(seq) => control.queue(wire::PONG, &seq.to_be_bytes())?,
            }
        }

        let had_reader = stdin.file.is_some();
        pump_stdin(&mut stdin, &mut io_channel, terminal)?;
        if had_reader && stdin.file.is_none() && !stdin.eof {
            control.queue(wire::STDIN_CLOSED, &[])?;
        }
        stdout.pump(&mut io_channel, shutdown.exited())?;
        stderr.pump(&mut io_channel, shutdown.exited())?;
        shutdown.reap(pid, &root, &mut gate, control)?;
        if shutdown.exited() {
            stdin.file.take();
        }

        if shutdown.exited() && stdout.file.is_none() && stderr.file.is_none() && !eof_sent {
            io_channel.queue(wire::OUTPUT_EOF, &[])?;
            eof_sent = true;
        }

        control.flush()?;
        io_channel.flush()?;
        if matches!(shutdown, Shutdown::Reported)
            && eof_sent
            && control.outgoing.is_empty()
            && io_channel.outgoing.is_empty()
        {
            control.await_shutdown();
            return Ok(());
        }
        if !(control.progressed || io_channel.progressed) {
            thread::sleep(Duration::from_millis(2));
        }
        control.progressed = false;
        io_channel.progressed = false;
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::OwnedFd;

    use super::*;

    /// Constructs a nonblocking transport with a host peer that stays open for the test.
    fn channel() -> (Channel, UnixStream) {
        let (endpoint, host) = UnixStream::pair().unwrap();
        endpoint.set_nonblocking(true).unwrap();
        (
            Channel {
                file: File::from(OwnedFd::from(endpoint)),
                received: Vec::new(),
                outgoing: Vec::new(),
                progressed: false,
            },
            host,
        )
    }

    #[test]
    fn gate_eof_only_reports_start_after_the_child_acknowledges_release() {
        for acknowledged in [false, true] {
            let (mut control, _host) = channel();
            let (socket, mut child) = UnixStream::pair().unwrap();
            let mut gate = StartGate {
                socket: File::from(OwnedFd::from(socket)),
                input: Vec::new(),
                state: GateState::Ready,
            };
            gate.release().unwrap();
            let mut start = [0];
            child.read_exact(&mut start).unwrap();
            assert_eq!(start, [wire::START]);
            if acknowledged {
                child
                    .write_all(&wire::encode(wire::STARTED, &[]).unwrap())
                    .unwrap();
                gate.poll(&mut control).unwrap();
                assert!(control.outgoing.is_empty());
            }
            // A fatal signal closes the socket on either side of the acknowledgement.
            drop(child);
            gate.poll(&mut control).unwrap();
            assert!(matches!(gate.state, GateState::Closed));
            assert_eq!(
                wire::decode(&mut control.outgoing).unwrap(),
                acknowledged.then_some((wire::STARTED, Vec::new()))
            );
        }
    }

    #[test]
    fn creation_wait_accepts_keepalive_and_only_continues_after_mounts() {
        let (mut control, mut peer) = channel();
        peer.write_all(&wire::encode(wire::PING, &42_u32.to_be_bytes()).unwrap())
            .unwrap();
        assert!(!creation_may_continue(&mut control, MountStage::Preparing).unwrap());
        peer.write_all(&wire::encode(wire::CONTINUE_CREATE, &[]).unwrap())
            .unwrap();
        assert!(creation_may_continue(&mut control, MountStage::Preparing).is_err());
        let mut pong = [0; 9];
        peer.read_exact(&mut pong).unwrap();
        assert_eq!(
            wire::decode(&mut pong.to_vec()).unwrap(),
            Some((wire::PONG, 42u32.to_be_bytes().to_vec()))
        );
        peer.write_all(&wire::encode(wire::CONTINUE_CREATE, &[]).unwrap())
            .unwrap();
        assert!(creation_may_continue(&mut control, MountStage::WaitingForHooks).unwrap());
    }

    #[test]
    fn stdout_backpressure_does_not_delay_stderr_eof() {
        let (mut io, _peer) = channel();
        let (out, mut writer) = pipe().unwrap();
        let (err, err_writer) = pipe().unwrap();
        nonblock(&out).unwrap();
        nonblock(&err).unwrap();
        let mut stdout = Output::new(Some(out), OutputStream::Stdout, false);
        let mut stderr = Output::new(Some(err), OutputStream::Stderr, false);
        writer.write_all(b"one").unwrap();
        stdout.pump(&mut io, false).unwrap();
        assert_eq!(
            wire::decode(&mut io.outgoing).unwrap(),
            Some((wire::STDOUT, b"one".to_vec()))
        );

        writer.write_all(b"two").unwrap();
        drop(writer);
        drop(err_writer);
        stdout.pump(&mut io, false).unwrap();
        stderr.pump(&mut io, false).unwrap();
        assert_eq!(
            wire::decode(&mut io.outgoing).unwrap(),
            Some((wire::STDERR_EOF, vec![]))
        );
        assert!(io.outgoing.is_empty());

        stdout.waiting_ack = false;
        stdout.pump(&mut io, false).unwrap();
        assert_eq!(
            wire::decode(&mut io.outgoing).unwrap(),
            Some((wire::STDOUT, b"two".to_vec()))
        );
        stdout.waiting_ack = false;
        stdout.pump(&mut io, false).unwrap();
        assert_eq!(
            wire::decode(&mut io.outgoing).unwrap(),
            Some((wire::STDOUT_EOF, vec![]))
        );
    }

    #[test]
    fn terminal_eof_respects_canonical_mode_and_user_selected_character() {
        let mut master = -1;
        let mut slave = -1;
        // SAFETY: openpty writes both descriptors. Null pointers request the default terminal setup.
        check(unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        })
        .unwrap();
        // SAFETY: openpty succeeded and transferred two fresh descriptors.
        let (master, mut slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
        nonblock(&slave).unwrap();
        let mut attr = std::mem::MaybeUninit::uninit();
        // SAFETY: attr is writable for the termios; success initializes it.
        let mut attr = unsafe {
            check(libc::tcgetattr(slave.as_raw_fd(), attr.as_mut_ptr())).unwrap();
            attr.assume_init()
        };
        for canonical in [true, false] {
            if canonical {
                attr.c_lflag |= libc::ICANON;
            } else {
                attr.c_lflag &= !libc::ICANON;
            }
            attr.c_cc[libc::VEOF] = 25;
            // SAFETY: the terminal descriptor stays open and attr is initialized.
            check(unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &attr) }).unwrap();
            let (mut io, mut peer) = channel();
            let mut stdin = Stdin {
                file: Some(master.try_clone().unwrap()),
                pending: Vec::new(),
                eof: false,
            };
            peer.write_all(&wire::encode(wire::STDIN, b"input").unwrap())
                .unwrap();
            peer.write_all(&wire::encode(wire::STDIN_EOF, &[]).unwrap())
                .unwrap();
            pump_stdin(&mut stdin, &mut io, true).unwrap();
            pump_stdin(&mut stdin, &mut io, true).unwrap();
            let mut buf = [0; 32];
            let n = slave.read(&mut buf).unwrap();
            assert_eq!(&buf[..n], b"input");
            if canonical {
                assert_eq!(slave.read(&mut buf).unwrap(), 0);
            } else {
                assert_eq!(
                    slave.read(&mut buf).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
        }
    }

    #[test]
    fn stdin_eof_closes_its_pipe_after_queued_bytes() {
        let (mut io, mut peer) = channel();
        let (mut reader, writer) = pipe().unwrap();
        nonblock(&reader).unwrap();
        let mut stdin = Stdin {
            file: Some(writer),
            pending: Vec::new(),
            eof: false,
        };
        peer.write_all(&wire::encode(wire::STDIN, b"input").unwrap())
            .unwrap();
        peer.write_all(&wire::encode(wire::STDIN_EOF, &[]).unwrap())
            .unwrap();
        pump_stdin(&mut stdin, &mut io, false).unwrap();
        pump_stdin(&mut stdin, &mut io, false).unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        pump_stdin(&mut stdin, &mut io, false).unwrap();
        let mut contents = Vec::new();
        reader.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"input");
    }
}
