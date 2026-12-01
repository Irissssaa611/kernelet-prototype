// SPDX-License-Identifier: MPL-2.0

//! Host-side validation and execution of OCI lifecycle hooks.
//!
//! The CLI runs `prestart`, `createRuntime`, `poststart` and `poststop` hooks
//! in the host runtime environment. A bundle can opt into host execution of
//! `createContainer` with the `org.asterinas.runkl.host-create-container=true`
//! annotation. The guest agent runs `startContainer` hooks from its boot spec.

use std::{
    fs::{File, OpenOptions},
    io::{self, Seek, Write},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, RawFd},
        unix::{
            fs::{MetadataExt, OpenOptionsExt},
            net::UnixStream,
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Command, ExitStatus},
    thread,
    time::{Duration, Instant},
};

use serde_json::Value;

use crate::{fail, proxy, unix};

/// OCI stages recognized during bundle validation, including the guest-side start hook.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum HookStage {
    Prestart,
    CreateRuntime,
    CreateContainer,
    StartContainer,
    Poststart,
    Poststop,
}

use HookStage::*;

pub(crate) const STAGES: &[HookStage] = &[
    Prestart,
    CreateRuntime,
    CreateContainer,
    StartContainer,
    Poststart,
    Poststop,
];

impl HookStage {
    /// Returns the configuration key and internal command-line spelling.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Prestart => "prestart",
            CreateRuntime => "createRuntime",
            CreateContainer => "createContainer",
            StartContainer => "startContainer",
            Poststart => "poststart",
            Poststop => "poststop",
        }
    }
}

/// Checks paths, argument lists, environment entries and timeouts for every recognized hook stage.
pub(crate) fn validate(config: &Value) -> io::Result<()> {
    let Some(hooks) = config.get("hooks") else {
        return Ok(());
    };
    if !hooks.is_object() {
        return fail("hooks must be an object");
    }
    if hooks["createContainer"]
        .as_array()
        .is_some_and(|list| !list.is_empty())
        && config["annotations"]["org.asterinas.runkl.host-create-container"] != "true"
    {
        return fail(
            "createContainer hooks run in the host environment and require annotation org.asterinas.runkl.host-create-container=true",
        );
    }
    for stage in STAGES {
        let Some(list) = hooks.get(stage.name()) else {
            continue;
        };
        for hook in list
            .as_array()
            .ok_or_else(|| io::Error::other("expected a hook array"))?
        {
            let path = hook["path"].as_str().unwrap_or("");
            if !Path::new(path).is_absolute() || path.as_bytes().contains(&0) {
                return fail("hook path must be absolute");
            }
            strings(hook, "args")?;
            for value in strings(hook, "env")? {
                if value
                    .split_once('=')
                    .is_none_or(|(name, _)| name.is_empty())
                {
                    return fail("invalid hook environment");
                }
            }
            if let Some(timeout) = hook.get("timeout")
                && timeout
                    .as_u64()
                    .filter(|n| *n > 0 && *n <= i32::MAX as u64)
                    .is_none()
            {
                return fail("invalid hook timeout");
            }
        }
    }
    Ok(())
}

/// Reads an optional hook argument or environment list, rejecting embedded NUL bytes.
fn strings<'a>(obj: &'a Value, key: &str) -> io::Result<Vec<&'a str>> {
    let Some(v) = obj.get(key) else {
        return Ok(Vec::new());
    };
    v.as_array()
        .ok_or_else(|| io::Error::other(format!("hook {key} must be an array")))?
        .iter()
        .map(|s| {
            s.as_str()
                .filter(|s| !s.as_bytes().contains(&0))
                .ok_or_else(|| io::Error::other(format!("invalid hook {key}")))
        })
        .collect()
}

/// Serializes a fresh input file for a single child, including children that never read stdin.
fn json_input(value: &impl serde::Serialize) -> io::Result<File> {
    // SAFETY: the literal is NUL-terminated. Success transfers a fresh descriptor.
    let raw = unsafe { libc::memfd_create(c"runkl-hook".as_ptr(), libc::MFD_CLOEXEC) };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned the sole owner of this descriptor.
    let mut file = unsafe { File::from_raw_fd(raw) };
    serde_json::to_writer(&mut file, value)?;
    file.rewind()?;
    Ok(file)
}

/// A start reservation is empty while start is active. Deletion extends the same
/// inode to signal cancellation without allocating data on a full state filesystem.
const CANCELLED_START_LEN: u64 = 1;

/// Tells any poststart worker to stop before deletion begins running poststop hooks.
/// The existing start reservation belongs to the pinned instance even across OCI ID reuse.
pub(crate) fn cancel(dir: &Path) -> io::Result<()> {
    match OpenOptions::new().write(true).open(dir.join("start.lock")) {
        Ok(file) => file.set_len(CANCELLED_START_LEN)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    }
    match File::open(dir.join("poststart.guard")) {
        // An active supervisor holds a shared lock through launch, cancellation and reap.
        // SAFETY: guard is a live file in this instance directory.
        Ok(guard) => {
            unix::check(unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_EX) }).map(|_| ())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Directory identity and optional creator lease available to a host hook.
pub(crate) enum Bundle<'a> {
    Pinned {
        directory: &'a File,
        bootstrap: &'a UnixStream,
    },
    Recorded(Option<(u64, u64)>),
}

impl Bundle<'_> {
    /// Pins the original working directory. Cleanup after removal uses the private instance
    /// directory, which remains accessible through its descriptor while poststop runs.
    fn directory(&self, state: &Value, stage: HookStage, instance: &Path) -> io::Result<File> {
        let saved = match self {
            Bundle::Pinned { directory, .. } => return directory.try_clone(),
            Bundle::Recorded(saved) => saved,
        };
        let path = state["bundle"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing bundle path"))?;
        let pinned = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path);
        match pinned {
            Ok(dir) => {
                let meta = dir.metadata()?;
                if *saved == Some((meta.dev(), meta.ino())) {
                    return Ok(dir);
                }
            }
            Err(err) if stage != Poststop => return Err(err),
            Err(_) => (),
        }
        if stage == Poststop {
            File::open(instance)
        } else {
            fail("original hook bundle is unavailable")
        }
    }
}

/// Builds the host command from the validated OCI hook and its own state input.
fn command_for_hook(hook: &Value, state: &Value, cwd_fd: RawFd) -> io::Result<Command> {
    let mut cmd = Command::new(
        hook["path"]
            .as_str()
            .ok_or_else(|| io::Error::other("missing hook path"))?,
    );
    let args = strings(hook, "args")?;
    if let Some((first, rest)) = args.split_first() {
        cmd.arg0(first).args(rest);
    }
    cmd.env_clear();
    if hook.get("env").is_some() {
        for env in strings(hook, "env")? {
            let (name, val) = env
                .split_once('=')
                .ok_or_else(|| io::Error::other("invalid hook environment"))?;
            cmd.env(name, val);
        }
    }
    // stdout is the instance hook log. Keep supervisor diagnostics on stderr.
    cmd.current_dir(format!("/proc/self/fd/{cwd_fd}"))
        .process_group(0)
        .stderr(io::stdout().as_fd().try_clone_to_owned()?)
        .stdin(json_input(state)?);
    proxy::inherit(&mut cmd, Vec::new(), proxy::HostSession::Inherit);
    Ok(cmd)
}

/// Runs one host hook in a private process group.
/// This supervisor survives loss of the CLI so it can terminate the group and reap its leader.
pub(crate) fn supervise(parent: u32, stage: &str, cwd_fd: RawFd, lease: RawFd) -> io::Result<()> {
    let stage = STAGES
        .iter()
        .copied()
        .find(|candidate| candidate.name() == stage && *candidate != StartContainer)
        .ok_or_else(|| io::Error::other("unrecognized host hook stage"))?;
    let (hook, state): (Value, Value) = serde_json::from_reader(io::stdin().lock())?;
    if cwd_fd < 3 || (lease >= 0 && (lease < 3 || lease == cwd_fd)) {
        return fail("invalid hook supervisor descriptors");
    }
    // The supervisor is a new, single-threaded executable. Explicit SIG_DFL
    // keeps its child waitable even when a manager inherited SIGCHLD=SIG_IGN.
    // SAFETY: SIG_DFL is a valid disposition for SIGCHLD.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error());
    }

    let _active = if stage == Poststart {
        let guard = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open("poststart.guard")?;
        // SAFETY: guard is live throughout hook execution.
        unix::check(unsafe { libc::flock(guard.as_raw_fd(), libc::LOCK_SH) })?;
        Some(guard)
    } else {
        None
    };
    let cancelled_fn = || {
        // SAFETY: getppid takes no arguments. Reparenting means the creator was lost.
        (unsafe { libc::getppid() } as u32 != parent)
            || (stage == Poststart && !std::fs::metadata("start.lock").is_ok_and(|f| f.len() == 0))
            || (lease >= 0 && unix::readable(lease, Duration::ZERO).unwrap_or(true))
    };
    if cancelled_fn() {
        return fail("hook cancelled before launch");
    }

    let mut cmd = command_for_hook(&hook, &state, cwd_fd)?;
    let limit = hook["timeout"].as_u64().map(Duration::from_secs);
    let started = Instant::now();
    // SAFETY: this internal entry point is single-threaded. The child execs the
    // hook and uses _exit on failure, without running any parent destructors.
    let pid = unix::check(unsafe { libc::fork() })?;
    if pid == 0 {
        let err = cmd.exec();
        eprintln!("could not execute hook: {err}");
        // SAFETY: terminates only our fork child after an unsuccessful exec.
        unsafe { libc::_exit(127) }
    }
    // Both sides establish the group; the parent can cancel even if exec is
    // still waiting for the hook file or interpreter.
    // SAFETY: pid names this supervisor's unreaped child.
    unsafe {
        libc::setpgid(pid, pid);
    }

    let exit = loop {
        let mut status = 0;
        // SAFETY: status is writable and pid is the supervisor's own child.
        match unix::check(unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) }) {
            Ok(0) => (),
            Ok(_) => break ExitStatus::from_raw(status),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        let expired = limit.is_some_and(|limit| started.elapsed() >= limit);
        if expired || cancelled_fn() {
            // SAFETY: SIGCHLD is waitable and no other thread can reap this PID.
            unsafe {
                libc::kill(-pid, libc::SIGKILL);
                libc::kill(pid, libc::SIGKILL);
            }
            loop {
                // SAFETY: waitpid accepts a null status pointer.
                match unix::check(unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) }) {
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    result => {
                        result?;
                        break;
                    }
                }
            }
            return fail(format!(
                "hook {} {}",
                hook["path"],
                if expired { "timed out" } else { "cancelled" }
            ));
        }
        thread::sleep(Duration::from_millis(10));
    };
    if !exit.success() {
        return fail(format!("hook {} exited with {exit}", hook["path"]));
    }
    Ok(())
}

/// Returns the configured hooks in declaration order after validation.
pub(crate) fn configured(config: &Value, stage: HookStage) -> &[Value] {
    config["hooks"][stage.name()]
        .as_array()
        .map_or(&[], Vec::as_slice)
}

/// Runs the host hooks for a stage in configuration order.
/// The first error ends the stage.
/// During `poststop`, each error is reported and subsequent hooks still run.
pub(crate) fn run(
    config: &Value,
    stage: HookStage,
    state: &Value,
    dir: &Path,
    bundle: Bundle,
) -> io::Result<()> {
    let list = configured(config, stage);
    if list.is_empty() {
        return Ok(());
    }
    let open_log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("hooks.log"));
    let mut log = match open_log {
        Ok(log) => log,
        Err(err) if stage == Poststop => {
            let _ = writeln!(io::stderr(), "runkl: cannot open poststop log: {err}");
            OpenOptions::new().write(true).open("/dev/null")?
        }
        Err(err) => return Err(err),
    };
    for hook in list {
        let result = (|| {
            let cwd = bundle.directory(state, stage, dir)?;
            let mut fds = vec![cwd.as_raw_fd()];
            let lease = if let Bundle::Pinned { bootstrap, .. } = &bundle {
                fds.push(bootstrap.as_raw_fd());
                bootstrap.as_raw_fd()
            } else {
                -1
            };
            let mut cmd = Command::new(std::env::current_exe()?);
            cmd.args([
                "--internal-host-hook",
                &std::process::id().to_string(),
                stage.name(),
                &cwd.as_raw_fd().to_string(),
                &lease.to_string(),
            ])
            .current_dir(dir)
            .stdin(json_input(&(hook, state))?)
            .stdout(log.try_clone()?);
            proxy::inherit(&mut cmd, fds, proxy::HostSession::New);
            let out = cmd.output()?;
            if out.status.success() {
                Ok(())
            } else {
                fail(format!(
                    "{} hook {}: {} {}",
                    stage.name(),
                    hook["path"],
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                ))
            }
        })();
        if let Err(err) = result {
            if stage != Poststop {
                return Err(err);
            }
            let _ = writeln!(log, "poststop: {err}");
            let _ = writeln!(io::stderr(), "runkl: poststop: {err}");
        }
    }
    Ok(())
}
