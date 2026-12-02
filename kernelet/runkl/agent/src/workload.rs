// SPDX-License-Identifier: MPL-2.0

//! Applies workload credentials, runs guest-side start hooks and executes the configured program.

use std::{
    fs::File,
    io::{self, Seek, Write},
    os::{fd::FromRawFd, unix::process::CommandExt},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

use crate::{
    check,
    spec::{Spec, invalid},
};

/// Linux capability ABI version and target PID passed to capset.
#[repr(C)]
struct CapHeader {
    version: u32,
    pid: i32,
}

/// One 32-bit word of each capability set.
/// The version 3 ABI takes two such records.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CapData {
    effective: u32,
    permitted: u32,
    inheritable: u32,
}

/// Sets workload resource limits while privileged, then applies credentials, umask and cwd.
pub(crate) fn attributes(spec: &Spec) -> io::Result<()> {
    for &(resource, soft, hard) in &spec.limits {
        let limit = libc::rlimit {
            rlim_cur: soft,
            rlim_max: hard,
        };
        // SAFETY: limit points to an initialized rlimit for this call.
        check(unsafe { libc::setrlimit(resource as _, &limit) })?;
    }
    credentials(spec)?;
    unsafe {
        libc::umask(spec.umask);
    }
    std::env::set_current_dir(&spec.cwd)
}

/// Applies the workload identity, bounding set and exec capability policy.
/// A hook worker also uses these credentials before executing image-supplied programs.
pub(crate) fn credentials(spec: &Spec) -> io::Result<()> {
    if spec.uid == u32::MAX || spec.gid == u32::MAX || spec.groups.contains(&u32::MAX) {
        return Err(invalid("invalid process UID or GID"));
    }
    let runkl_protocol::spec::CapabilitySets {
        bounding,
        effective,
        permitted,
        inheritable,
        ambient,
    } = spec.caps;
    spec.caps.validate(spec.uid, spec.no_new_privs)?;

    const LINUX_CAPABILITY_VERSION_3: u32 = 0x20080522;
    let header = CapHeader {
        version: LINUX_CAPABILITY_VERSION_3,
        pid: 0,
    };
    if inheritable & !bounding != 0 {
        // A later capset may retain inheritable bits outside the new bound, but
        // cannot add them. Set these while the agent still has its original bound.
        let mut current = [CapData::default(); 2];
        // SAFETY: the v3 header selects two writable repr(C) capability records.
        check(unsafe { libc::syscall(libc::SYS_capget, &header, current.as_mut_ptr()) as i32 })?;
        for (i, word) in current.iter_mut().enumerate() {
            word.inheritable = (inheritable >> (i * 32)) as u32;
        }
        // SAFETY: the initialized records retain the trusted child's effective and permitted sets.
        check(unsafe { libc::syscall(libc::SYS_capset, &header, current.as_ptr()) as i32 })?;
    }

    for cap in 0..64 {
        let bit = 1u64 << cap;
        // SAFETY: PR_CAPBSET_READ takes a capability number and no pointer arguments.
        match check(unsafe { libc::prctl(libc::PR_CAPBSET_READ, cap, 0usize, 0usize, 0usize) }) {
            Ok(0) if bounding & bit != 0 => {
                return Err(invalid("requested capability outside bounding set"));
            }
            Ok(1) if bounding & bit == 0 => {
                // SAFETY: PR_CAPBSET_DROP takes the same scalar capability number.
                check(unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap, 0usize, 0usize, 0usize) })?;
            }
            Err(e)
                if e.raw_os_error() == Some(libc::EINVAL)
                    && (bounding | effective | permitted | inheritable | ambient) & bit == 0 => {}
            Err(e) => return Err(e),
            _ => (),
        }
    }

    if spec.uid != 0 && (permitted | effective) != 0 {
        // SAFETY: PR_SET_KEEPCAPS takes a scalar boolean.
        check(unsafe { libc::prctl(libc::PR_SET_KEEPCAPS, 1usize, 0usize, 0usize, 0usize) })?;
    }
    // SAFETY: The slice contains exactly len initialized gid_t values.
    check(unsafe { libc::setgroups(spec.groups.len(), spec.groups.as_ptr()) })?;
    check(unsafe { libc::setresgid(spec.gid, spec.gid, spec.gid) })?;
    check(unsafe { libc::setresuid(spec.uid, spec.uid, spec.uid) })?;

    let mut sets = [CapData::default(); 2];
    for (i, set) in sets.iter_mut().enumerate() {
        let shift = i * 32;
        *set = CapData {
            effective: (effective >> shift) as u32,
            permitted: (permitted >> shift) as u32,
            inheritable: (inheritable >> shift) as u32,
        };
    }
    // SAFETY: The v3 repr(C) header requires exactly two initialized repr(C) CapData words.
    check(unsafe { libc::syscall(libc::SYS_capset, &header, sets.as_ptr()) as i32 })?;

    for cap in 0..64 {
        if ambient & (1u64 << cap) != 0 {
            // SAFETY: the RAISE operation takes a scalar capability number in argument three.
            check(unsafe {
                libc::prctl(
                    libc::PR_CAP_AMBIENT,
                    libc::PR_CAP_AMBIENT_RAISE,
                    cap,
                    0usize,
                    0usize,
                )
            })?;
        }
    }

    if spec.no_new_privs {
        // SAFETY: PR_SET_NO_NEW_PRIVS accepts one scalar flag and three zero arguments.
        check(unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize) })?;
    }
    Ok(())
}

/// Builds a command with the configured argv and a fresh environment populated from OCI entries.
fn command(exe: &str, args: &[String], env: &[String]) -> io::Result<Command> {
    let mut cmd = Command::new(exe);
    if let Some(first) = args.first() {
        cmd.arg0(first).args(&args[1..]);
    }
    cmd.env_clear();
    for var in env {
        let (key, value) = var
            .split_once('=')
            .ok_or_else(|| invalid("invalid environment entry"))?;
        cmd.env(key, value);
    }
    Ok(cmd)
}

/// Runs guest `startContainer` hooks in declaration order in the hook worker.
/// Each receives OCI state on stdin with the workload's guest PID.
/// A failed hook stops the sequence.
/// On timeout, the worker kills the hook process group and reaps the hook.
pub(crate) fn run_hooks(spec: &Spec, workload_pid: i32) -> io::Result<()> {
    if spec.hooks.is_empty() {
        return Ok(());
    }
    let mut state: serde_json::Value = spec.state.clone();
    state["pid"] = workload_pid.into();
    let mut bytes = serde_json::to_vec(&state)?;
    bytes.push(b'\n');
    for hook in &spec.hooks {
        // Give each hook its own inode and open-file offset. A hook that keeps
        // stdin open cannot disturb the state seen by the next hook.
        // SAFETY: The name is a static C string; success transfers a new owned descriptor to File.
        let mut input = unsafe {
            File::from_raw_fd(check(libc::syscall(
                libc::SYS_memfd_create,
                c"hook-state".as_ptr(),
                libc::MFD_CLOEXEC,
            ) as i32)?)
        };
        input.write_all(&bytes)?;
        input.rewind()?;
        let mut child = command(&hook.path, &hook.args, &hook.env)?
            .stdin(Stdio::from(input))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()?;
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    return Err(io::Error::other(format!(
                        "startContainer hook {}: {status}",
                        hook.path
                    )));
                }
                break;
            }
            if hook.timeout_secs > 0 && start.elapsed() >= Duration::from_secs(hook.timeout_secs) {
                unsafe {
                    libc::kill(-(child.id() as i32), libc::SIGKILL);
                }
                // The hook may have moved out of its original process group.
                if let Err(error) = child.kill()
                    && error.raw_os_error() != Some(libc::ESRCH)
                {
                    return Err(error);
                }
                child.wait()?;
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "startContainer hook timed out",
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
    Ok(())
}

/// Replaces the prepared child with the configured program.
/// Returns only on error.
pub(crate) fn start(spec: &Spec) -> io::Result<()> {
    let exe = spec
        .args
        .first()
        .ok_or_else(|| invalid("no configured process"))?;
    Err(command(exe, &spec.args, &spec.env)?.exec())
}
