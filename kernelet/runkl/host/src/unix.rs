// SPDX-License-Identifier: MPL-2.0

//! Linux descriptor, signal and terminal operations used by the host CLI and proxy.

use std::{
    fs::File,
    io, mem,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::Path,
    ptr,
    time::{Duration, Instant},
};

/// Converts a negative libc return value to the current OS error.
pub(crate) fn check(n: libc::c_int) -> io::Result<libc::c_int> {
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n)
    }
}

/// Polls a borrowed descriptor for input, hangup or error until the timeout.
/// Callers use pidfd readiness to detect process exit.
pub(crate) fn readable(fd: RawFd, timeout: Duration) -> io::Result<bool> {
    let mut p = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let start = Instant::now();
    loop {
        let left = timeout
            .saturating_sub(start.elapsed())
            .as_millis()
            .min(i32::MAX as u128) as i32;
        // SAFETY: p describes one writable pollfd for the entire call.
        let n = unsafe { libc::poll(&mut p, 1, left) };
        if n >= 0 {
            return Ok(n != 0);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Reads the peer's effective UID at connect time from Unix socket credentials.
pub(crate) fn peer_uid(sock: &UnixStream) -> io::Result<u32> {
    // SAFETY: integer fields in ucred admit zero, and getsockopt fills them below.
    let mut cred: libc::ucred = unsafe { mem::zeroed() };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len are writable and initialized to the exact SO_PEERCRED size.
    check(unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    })?;
    Ok(cred.uid)
}

/// Reads terminal rows, columns, pixel width and pixel height for a guest resize.
pub(crate) fn winsize(fd: RawFd) -> io::Result<[u16; 4]> {
    // SAFETY: zero initializes every integer field in the winsize buffer.
    let mut win: libc::winsize = unsafe { mem::zeroed() };
    // SAFETY: the winsize buffer outlives the TIOCGWINSZ request.
    check(unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut win) })?;
    Ok([win.ws_row, win.ws_col, win.ws_xpixel, win.ws_ypixel])
}

/// Releases the foreground CLI's copies of pipe and socket writers after startup.
/// Each proxy worker can then expose guest stream EOF while the CLI waits for exit.
pub(crate) fn release_stream_pipes() -> io::Result<()> {
    let null = File::options().read(true).write(true).open("/dev/null")?;
    for fd in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
        let mut stat = mem::MaybeUninit::uninit();
        // SAFETY: fstat initializes the complete structure on success.
        if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } < 0 {
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EBADF) {
                continue;
            }
            return Err(err);
        }
        let mode = unsafe { stat.assume_init() }.st_mode & libc::S_IFMT;
        if matches!(mode, libc::S_IFSOCK | libc::S_IFIFO) {
            // SAFETY: null remains open and the proxy already inherited this output.
            check(unsafe { libc::dup2(null.as_raw_fd(), fd) })?;
        }
    }
    Ok(())
}

/// Creates a host PTY, sends its master to the manager over the console socket,
/// and returns the raw slave for the proxy. The guest PTY supplies line discipline.
pub(crate) fn console(socket: &Path, rows: u16, cols: u16) -> io::Result<File> {
    let sock = UnixStream::connect(socket)?;
    let (mut master, mut slave) = (-1, -1);
    let win = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: master and slave are writable output slots. Null name and termios are optional;
    // the initial winsize lives through openpty.
    check(unsafe { libc::openpty(&mut master, &mut slave, ptr::null_mut(), ptr::null(), &win) })?;
    // SAFETY: openpty succeeded and transferred two distinct, fresh descriptors.
    let master = unsafe { OwnedFd::from_raw_fd(master) };
    // SAFETY: this takes ownership of the other, previously unowned descriptor.
    let slave = unsafe { File::from_raw_fd(slave) };
    // SAFETY: slave is live and F_SETFD takes an integer flag mask.
    check(unsafe { libc::fcntl(slave.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) })?;

    // SAFETY: a zeroed termios contains plain integer fields.
    let mut attrs: libc::termios = unsafe { mem::zeroed() };
    // SAFETY: the live slave and attrs output buffer have the required ABI types.
    check(unsafe { libc::tcgetattr(slave.as_raw_fd(), &mut attrs) })?;
    // SAFETY: tcgetattr initialized attrs before this in-place conversion.
    unsafe { libc::cfmakeraw(&mut attrs) };
    // SAFETY: attrs remains initialized and borrowed until tcsetattr returns.
    check(unsafe { libc::tcsetattr(slave.as_raw_fd(), libc::TCSANOW, &attrs) })?;

    let mut path = [0i8; 128];
    // SAFETY: path is writable for path.len() chars and master is an open PTY.
    let err = unsafe { libc::ptsname_r(master.as_raw_fd(), path.as_mut_ptr(), path.len()) };
    if err != 0 {
        return Err(io::Error::from_raw_os_error(err));
    }
    // SAFETY: ptsname_r succeeded, so path contains a NUL-terminated slave name.
    let name_len = unsafe { std::ffi::CStr::from_ptr(path.as_ptr()) }
        .to_bytes()
        .len();

    let mut iov = libc::iovec {
        iov_base: path.as_mut_ptr().cast(),
        iov_len: name_len,
    };
    // CMSG_FIRSTHDR needs alignment suitable for cmsghdr.
    let mut control = [0usize; 8];
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = control.as_mut_ptr().cast();
    // SAFETY: the word array aligns cmsghdr, holds the entire CMSG_SPACE
    // checked below, and outlives sendmsg along with the iovec and master fd.
    unsafe {
        msg.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
        assert!(msg.msg_controllen <= size_of_val(&control));
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
        ptr::write_unaligned(libc::CMSG_DATA(cmsg).cast::<RawFd>(), master.as_raw_fd());
        if libc::sendmsg(sock.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(slave)
}

/// Keeps the caller's terminal in byte mode during a foreground interactive run.
/// The guest PTY processes line editing and control bytes.
pub(crate) struct RawTerminal(libc::termios);

impl RawTerminal {
    /// Puts stdin into raw mode and saves the settings for restoration on drop.
    pub(crate) fn enter() -> io::Result<Self> {
        // SAFETY: termios contains plain integer fields; tcgetattr initializes it.
        let mut saved: libc::termios = unsafe { mem::zeroed() };
        // SAFETY: saved is a valid output buffer for the stdin terminal attributes.
        check(unsafe { libc::tcgetattr(0, &mut saved) })?;
        let mut raw = saved;
        // SAFETY: raw is our writable copy of the saved terminal attributes.
        unsafe { libc::cfmakeraw(&mut raw) };
        // SAFETY: raw is initialized and remains live during the call.
        check(unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw) })?;
        Ok(Self(saved))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        // SAFETY: self.0 is the saved termios for this terminal.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.0) };
    }
}

// A foreground run is itself a signal target in shell pipelines. The proxy
// occupies a separate session, so forward terminal and termination signals by
// pidfd for the entire foreground wait and restore the caller's dispositions.
static FOREGROUND_PIDFD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Forwards a host signal through the active proxy pidfd while preserving errno.
extern "C" fn signal_foreground(signo: libc::c_int) {
    let fd = FOREGROUND_PIDFD.load(std::sync::atomic::Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: async-signal-safe syscall using a kernel pidfd and null siginfo.
        unsafe {
            let errno = libc::__errno_location();
            let saved = *errno;
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd,
                signo,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            );
            *errno = saved;
        }
    }
}

/// Owns the proxy pidfd and saved signal dispositions during a foreground run.
pub(crate) struct Foreground {
    _pidfd: OwnedFd,
    saved: Vec<(i32, libc::sigaction)>,
}

impl Foreground {
    /// Installs forwarding for foreground termination and user signals. Dropping
    /// the guard restores each disposition installed successfully.
    pub(crate) fn new(fd: OwnedFd) -> io::Result<Self> {
        FOREGROUND_PIDFD.store(fd.as_raw_fd(), std::sync::atomic::Ordering::Relaxed);
        let mut guard = Self {
            _pidfd: fd,
            saved: Vec::new(),
        };
        for signo in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGTERM,
            libc::SIGUSR1,
            libc::SIGUSR2,
        ] {
            // SAFETY: both actions have Linux's expected layout. The handler
            // only reads an atomic and signals the retained descriptor.
            unsafe {
                let mut act: libc::sigaction = mem::zeroed();
                let mut old = mem::zeroed();
                libc::sigemptyset(&mut act.sa_mask);
                act.sa_flags = libc::SA_RESTART;
                act.sa_sigaction = signal_foreground as *const () as usize;
                check(libc::sigaction(signo, &act, &mut old))?;
                guard.saved.push((signo, old));
            }
        }
        Ok(guard)
    }
}

impl Drop for Foreground {
    fn drop(&mut self) {
        for (sig, old) in &self.saved {
            // SAFETY: this is the previous disposition for exactly this signal.
            unsafe {
                libc::sigaction(*sig, old, ptr::null_mut());
            }
        }
        FOREGROUND_PIDFD.store(-1, std::sync::atomic::Ordering::Relaxed);
    }
}
