// SPDX-License-Identifier: MPL-2.0

//! Implements host-side OCI lifecycle operations.
//!
//! Creation reserves the ID, imports the bundle, and waits for the PID proxy
//! to prepare the guest. An instance lock protects create and delete.
//! Start holds a separate reservation during hook execution so a forced delete
//! can cancel startup. Hooks can query public state throughout each operation.

use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    os::{fd::AsRawFd, unix::net::UnixStream},
    path::{Path, PathBuf},
    process::{Child, Command},
    time::Duration,
};

use serde_json::{Value, json};

use crate::{
    Flags, bundle, fail, hooks,
    ipc::{self, Action},
    proxy,
    state::{self, Container, ContainerStatus},
    unix, workload_root,
};

/// Bundle, console and process-management options for `create` and `run`.
#[derive(Default)]
pub(crate) struct Options {
    pub bundle: Option<PathBuf>,
    pub pidfile: Option<PathBuf>,
    pub console: Option<PathBuf>,
    pub detach: bool,
}

/// Sends SIGKILL through the instance's pidfd and waits up to 15 seconds for exit.
fn stop_proxy(pidfd: &impl AsRawFd) -> io::Result<()> {
    if unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd.as_raw_fd(),
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0,
        )
    } < 0
    {
        let e = io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ESRCH) {
            return Err(e);
        }
    }
    if !unix::readable(pidfd.as_raw_fd(), Duration::from_secs(15))? {
        return fail("PID proxy did not terminate");
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum DeleteMode {
    Normal,
    Force,
}

/// Tears down an instance while its operation lock is held. Waits for sandbox
/// registration before asking the bridge to delete it. A poststop hook error
/// is reported to stderr and reclamation continues.
fn reclaim(node: &Container, root: &Path, id: &str, mode: DeleteMode) -> io::Result<()> {
    let (record, status) = node.effective_state()?;
    if mode == DeleteMode::Force {
        hooks::cancel(node.path())?;
    }
    if status == ContainerStatus::Running && mode == DeleteMode::Normal {
        return fail("container is running");
    }
    if let Some(fd) = state::live_proxy(node, &record)
        .map_err(|e| io::Error::other(format!("check proxy identity: {e}")))?
    {
        if status != ContainerStatus::Stopped {
            // Killing the prepared process is supported before 'start'.
            let _ = node.request(Action::Signal {
                signal: libc::SIGKILL,
            });
        }
        if !unix::readable(fd.as_raw_fd(), Duration::from_secs(2))? {
            // Do not truncate output from a successfully exited workload in an
            // ordinary delete. An explicit force delete also cancels blocked I/O.
            if status == ContainerStatus::Stopped && mode == DeleteMode::Normal {
                return fail("PID proxy is still draining output");
            }
            stop_proxy(&fd)?;
        }
    }
    match File::open(node.path().join("setup.lock")) {
        Ok(file) => {
            unix::check(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) })?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    if node.path().join("instance").try_exists()? {
        let output = proxy::sandbox()
            .current_dir(node.path())
            .args(["delete", "instance"])
            .output()
            .map_err(|e| io::Error::other(format!("invoke sandbox deletion: {e}")))?;
        if !output.status.success() {
            return fail(format!(
                "sandbox cleanup failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }
    // Reentrant poststop state queries must also see termination when the
    // proxy died before it could publish a final record.
    // Free task-local disks before publishing stopped state. Even if state
    // storage filled while the workload ran, deletion can now make progress.
    workload_root::release(node.path())?;
    let mut final_record = node.record()?;
    if final_record.status != ContainerStatus::Stopped {
        final_record.status = ContainerStatus::Stopped;
        if let Err(err) = node.save(&final_record) {
            // The sandbox is already gone. Completing retirement also removes
            // the stale state when a full state filesystem prevents replacement.
            eprintln!("runkl: could not publish stopped state during delete: {err}");
        }
    }
    let mut stopped = node.public()?;
    stopped["status"] = json!("stopped");
    stopped["pid"] = json!(0);
    if let Err(e) = hooks::run(
        &node.config()?,
        hooks::HookStage::Poststop,
        &stopped,
        node.path(),
        hooks::Bundle::Recorded(record.bundle_identity),
    ) {
        eprintln!("runkl: poststop: {e}");
    }
    node.retire(root, id)
        .map_err(|e| io::Error::other(format!("remove instance data for {id}: {e}")))
}

/// Deletes a stopped or prepared container. A running container requires force.
/// Forced deletion can also reclaim an unpublished reservation after interrupted creation.
pub(crate) fn delete(root: &Path, id: &str, mode: DeleteMode) -> io::Result<()> {
    let node = match Container::lookup(root, id) {
        Err(e) if mode == DeleteMode::Force && e.kind() == io::ErrorKind::NotFound => {
            return state::clean_unpublished(root, id);
        }
        result => result?,
    };
    let _start = if mode == DeleteMode::Normal {
        Some(node.start_guard()?)
    } else {
        None
    };
    let _guard = match node.operation() {
        Err(e) if mode == DeleteMode::Force && e.kind() == io::ErrorKind::NotFound => {
            return state::clean_unpublished(root, id);
        }
        result => result?,
    };
    reclaim(&node, root, id, mode)
}

/// A foreground run can use the caller's TTY directly.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum ConsolePolicy {
    Detached,
    Foreground,
}

/// Spawns the PID proxy in its own session and returns the CLI side of the
/// bootstrap connection. A detached terminal needs a caller-owned console socket.
fn create_proxy(
    node: &Container,
    root: &workload_root::PreparedRoot,
    console_size: Option<[u16; 2]>,
    console: Option<&Path>,
    console_policy: ConsolePolicy,
) -> io::Result<(Child, UnixStream)> {
    let disk = root.disk().as_raw_fd();
    let (caller, child_socket) = UnixStream::pair()?;
    caller.set_read_timeout(Some(proxy::PREPARATION_TIMEOUT + Duration::from_secs(10)))?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.current_dir(node.path())
        .arg("--internal-proxy")
        .arg(child_socket.as_raw_fd().to_string())
        .arg(disk.to_string());
    let mut inherited = vec![child_socket.as_raw_fd(), disk];
    if let Some(dir) = root.publication_directory() {
        cmd.arg(dir.as_raw_fd().to_string());
        inherited.push(dir.as_raw_fd());
    }
    match (console, console_size) {
        (Some(path), Some([rows, cols])) => {
            let slave = unix::console(path, rows, cols)?;
            cmd.stdin(slave.try_clone()?)
                .stdout(slave.try_clone()?)
                .stderr(slave);
        }
        (None, Some(_)) if console_policy == ConsolePolicy::Detached => {
            return fail("a detached terminal requires --console-socket");
        }
        (Some(_), None) => return fail("--console-socket requires process.terminal=true"),
        _ => (),
    }
    proxy::inherit(&mut cmd, inherited, proxy::HostSession::New);
    Ok((cmd.spawn()?, caller))
}

/// Attempts forced cleanup and includes any cleanup failure in the original diagnostic.
fn rollback<T>(err: io::Error, node: &Container, root: &Path, id: &str) -> io::Result<T> {
    match reclaim(node, root, id, DeleteMode::Force) {
        Ok(()) => Err(err),
        Err(cleanup) => fail(format!("{err}; cleanup of {id}: {cleanup}")),
    }
}

/// Reads a preparation milestone while the instance log still exists for diagnostics.
fn preparation_reply(sock: &mut UnixStream, node: &Container) -> io::Result<Value> {
    match ipc::response(sock) {
        Ok(message) => Ok(message),
        Err(err) => {
            // Create rollback removes the private state directory. Include the
            // helper's final diagnostic while the caller can still see it.
            let mut tail = Vec::new();
            if let Ok(mut file) = File::open(node.path().join("sandbox.log")) {
                let offset = file.metadata()?.len().saturating_sub(4096);
                file.seek(SeekFrom::Start(offset))?;
                file.take(4096).read_to_end(&mut tail)?;
            }
            fail(format!(
                "guest preparation failed: {err} {}",
                String::from_utf8_lossy(&tail).trim_end()
            ))
        }
    }
}

/// Reserves an instance, imports its bundle and prepares its initial process.
/// Returns the instance and proxy child after create hooks and PID-file publication.
/// Failures during preparation trigger reclamation while the reservation is locked.
pub(crate) fn create(
    root: &Path,
    id: &str,
    opt: &Options,
    console_policy: ConsolePolicy,
    flags: &Flags,
) -> io::Result<(Container, Child)> {
    let bundle_dir = File::open(opt.bundle.as_deref().unwrap_or(Path::new(".")))?;
    let bundle = fs::read_link(format!("/proc/self/fd/{}", bundle_dir.as_raw_fd()))?;
    let file = bundle::open_config(&bundle_dir)?;
    let cfg: Value = runkl_protocol::spec::read_json(file)?;
    if !cfg["linux"]["seccomp"].is_null() {
        flags.log(
            "warning",
            "ignoring linux.seccomp: the requested syscall filter will not be applied to the guest workload",
        );
    }
    let mut guest = crate::config::parse(&cfg)?;
    for mount in &guest.mounts {
        if mount.ty == "bind" {
            flags.log(
                "warning",
                &format!(
                    "importing {} into the private block image without host synchronization",
                    mount.dest
                ),
            );
        }
        if mount.ty == "mqueue" {
            flags.log(
                "warning",
                &format!(
                    "skipping mqueue mount at {}: Asterinas does not support POSIX message queues",
                    mount.dest
                ),
            );
        }
    }
    let configured_root = Path::new(crate::config::text(&cfg["root"]["path"])?);
    let rootfs = bundle::open_root(&bundle_dir, configured_root)?;
    hooks::validate(&cfg)?;
    let (node, _guard) = Container::reserve(root, id, &bundle, &bundle_dir, &cfg)?;
    let create = (|| -> io::Result<Child> {
        let mut prepared = node.public()?;
        prepared["status"] = json!("created");
        guest.state = prepared;
        let stages = [
            hooks::HookStage::Prestart,
            hooks::HookStage::CreateRuntime,
            hooks::HookStage::CreateContainer,
        ];
        guest.wait_for_create_hooks = stages
            .iter()
            .any(|stage| !hooks::configured(&cfg, *stage).is_empty());
        let prepared_root = workload_root::prepare(&rootfs, node.path(), &guest, id, &cfg)?;
        let (mut proxy, mut sock) = create_proxy(
            &node,
            &prepared_root,
            guest.console_size,
            opt.console.as_deref(),
            console_policy,
        )?;
        let mut record = node.record()?;
        record.proxy = proxy.id();
        record.birth = Some(state::birth(proxy.id())?);
        if let Err(err) = node.save(&record) {
            let _ = proxy.kill();
            let _ = proxy.wait();
            return Err(err);
        }
        let pidfile = opt.pidfile.as_ref().map(std::path::absolute).transpose()?;
        ipc::send(
            &mut sock,
            &json!({"boot":true, "memoryBytes":prepared_root.memory_bytes, "pidfile":pidfile, "createHooks":guest.wait_for_create_hooks}),
        )?;
        if guest.wait_for_create_hooks {
            if preparation_reply(&mut sock, &node)?["phase"] != "mountsReady" {
                return fail("expected guest mount preparation before host create hooks");
            }
            let creating = node.public()?;
            for stage in stages {
                hooks::run(
                    &cfg,
                    stage,
                    &creating,
                    node.path(),
                    hooks::Bundle::Pinned {
                        directory: &bundle_dir,
                        bootstrap: &sock,
                    },
                )?;
            }
            prepared_root.verify_after_hooks(&bundle::open_root(&bundle_dir, configured_root)?)?;
            node.request(Action::ContinueCreate)?;
        }
        let ready = preparation_reply(&mut sock, &node)?;
        if !ready.is_object() || ready.get("phase").is_some() {
            return fail("expected final guest preparation acknowledgement");
        }
        node.request(Action::CommitCreate)?;
        Ok(proxy)
    })();
    match create {
        Ok(child) => Ok((node, child)),
        Err(err) => rollback(err, &node, root, id),
    }
}

/// Starts a prepared instance and runs its poststart hooks.
/// The start reservation covers the guest and hook waits, while force-delete can acquire
/// the operation lock. An accepted startup that fails reacquires that lock for rollback
/// if deletion has not already reclaimed the instance.
pub(crate) fn start(node: &Container, root: &Path, id: &str) -> io::Result<()> {
    let _start = node.start_guard()?;
    let (cfg, bundle_identity) = {
        let _operation = node.operation()?;
        let cfg = node.config()?;
        let (record, status) = node.effective_state()?;
        if status != ContainerStatus::Created {
            return fail("container must be created before start");
        }
        if cfg["process"].is_null() {
            return rollback(
                io::Error::other("bundle contains no process to start"),
                node,
                root,
                id,
            );
        }
        (cfg, record.bundle_identity)
    };
    // Keep only the start reservation across guest and external hook waits.
    // A concurrent force-delete can now terminate the instance and wake us.
    let transition = match node.request(Action::Start) {
        // A concurrent signal can terminate the prepared process before the
        // proxy accepts START. Preserve that observable exit even if the
        // connection closes before delivering an explicit invalid-state reply.
        Err(err)
            if err.kind() == io::ErrorKind::InvalidInput
                || node
                    .record()
                    .is_ok_and(|record| record.wait_status.is_some()) =>
        {
            return Err(err);
        }
        Err(err) => Err(err),
        Ok(()) => node.public().and_then(|public| {
            hooks::run(
                &cfg,
                hooks::HookStage::Poststart,
                &public,
                node.path(),
                hooks::Bundle::Recorded(bundle_identity),
            )
        }),
    };
    if let Err(err) = transition {
        match node.operation() {
            Ok(_operation) => return rollback(err, node, root, id),
            Err(_) => return Err(err),
        }
    }
    Ok(())
}

/// Requests signal delivery to a created or running guest process. A successful
/// reply acknowledges delivery, including for signals the process can handle.
pub(crate) fn kill(node: &Container, sig: i32) -> io::Result<()> {
    let (_, status) = node.effective_state()?;
    if !matches!(status, ContainerStatus::Created | ContainerStatus::Running) {
        return fail("container has no live initial process");
    }
    node.request(Action::Signal { signal: sig })
}

/// Creates and starts an instance. A detached run returns after start. A foreground
/// run waits for the proxy, reclaims the instance and returns the shell exit code.
pub(crate) fn run(root: &Path, id: &str, opt: &Options, flags: &Flags) -> io::Result<i32> {
    let policy = if opt.detach {
        ConsolePolicy::Detached
    } else {
        ConsolePolicy::Foreground
    };
    let (node, mut child) = create(root, id, opt, policy, flags)?;
    let _signals = if opt.detach {
        None
    } else {
        let setup = (|| -> io::Result<_> {
            let fd = state::live_proxy(&node, &node.record()?)?
                .ok_or_else(|| io::Error::other("PID proxy terminated before start"))?;
            unix::Foreground::new(fd)
        })();
        match setup {
            Ok(guard) => Some(guard),
            Err(err) => {
                let _guard = node.operation()?;
                return rollback(err, &node, root, id);
            }
        }
    };

    let _terminal =
        if !opt.detach && opt.console.is_none() && node.config()?["process"]["terminal"] == true {
            match unix::RawTerminal::enter() {
                Ok(terminal) => Some(terminal),
                Err(err) => {
                    let _guard = node.operation()?;
                    return rollback(err, &node, root, id);
                }
            }
        } else {
            None
        };
    if !opt.detach
        && let Err(err) = unix::release_stream_pipes()
    {
        let _guard = node.operation()?;
        return rollback(err, &node, root, id);
    }

    start(&node, root, id)?;
    if opt.detach {
        return Ok(0);
    }

    use std::os::unix::process::ExitStatusExt;
    let exit = child.wait()?;
    match node.operation() {
        Ok(_guard) => reclaim(&node, root, id, DeleteMode::Normal)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => (), // A concurrent delete completed first.
        Err(e) => return Err(e),
    }
    Ok(exit
        .code()
        .unwrap_or_else(|| 128 + exit.signal().unwrap_or(0)))
}
