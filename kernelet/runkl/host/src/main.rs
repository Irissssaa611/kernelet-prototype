// SPDX-License-Identifier: MPL-2.0

//! Host CLI for running an OCI bundle inside an Asterinas kernelet.
//!
//! Each CLI invocation opens the runtime state directory.
//! On creation the CLI re-executes this binary as a long-lived PID proxy.
//! Container managers can wait on that host PID while later CLI invocations
//! use the instance's control socket to start or signal the prepared guest process.

mod agent_transport;
mod bootstrap;
mod bundle;
mod config;
mod hooks;
mod ipc;
mod lifecycle;
mod proxy;
mod state;
mod unix;
mod workload_root;

use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde_json::{Value, json};

use crate::{lifecycle::Options, state::Container};

const HELP: &str = "Usage: runkl [GLOBAL OPTIONS] COMMAND [OPTIONS]

Global options:
  --root DIR                State directory (default: /run/runkl)
  --log FILE                Write diagnostics to FILE (default: stderr)
  --log-format text|json    Diagnostic format (default: text)
  --debug                   Enable debug diagnostics
  --cgroup-manager disabled Accept the manager's disabled OCI cgroup profile
  -h, --help                Print this help
  -v, --version             Print version information

Commands:
  create [BUNDLE OPTIONS] ID
  start ID
  state ID
  list [-f|--format table|json] [-q|--quiet]
  kill ID [SIGNAL]          Signal name or number (default: TERM)
  kill -a|--all ID KILL     The --all form requires SIGKILL
  delete [-f|--force] ID
  run [-d|--detach] [BUNDLE OPTIONS] ID
  features

Bundle options for create and run:
  -b, --bundle DIR          OCI bundle directory (default: current directory)
  --pid-file FILE           Write the PID proxy's host PID to FILE
  --console-socket SOCK     Send the PTY master to SOCK (process.terminal=true).
                            Terminal create and detached terminal run require SOCK.
                            Foreground terminal run can use the caller's terminal.";

/// Returns a CLI or protocol error carrying the supplied diagnostic.
pub(crate) fn fail<T>(message: impl ToString) -> io::Result<T> {
    Err(io::Error::other(message.to_string()))
}

/// Parses a Linux signal number or a supported name, with an optional `SIG` prefix.
fn signal(name: &str) -> io::Result<i32> {
    if let Ok(n) = name.parse::<i32>()
        && (0..=libc::SIGRTMAX()).contains(&n)
    {
        return Ok(n);
    }
    let input = name.to_ascii_uppercase();
    let key = input.strip_prefix("SIG").unwrap_or(&input);
    let n = match key {
        "HUP" => libc::SIGHUP,
        "INT" => libc::SIGINT,
        "QUIT" => libc::SIGQUIT,
        "ILL" => libc::SIGILL,
        "TRAP" => libc::SIGTRAP,
        "ABRT" | "IOT" => libc::SIGABRT,
        "BUS" => libc::SIGBUS,
        "FPE" => libc::SIGFPE,
        "KILL" => libc::SIGKILL,
        "USR1" => libc::SIGUSR1,
        "SEGV" => libc::SIGSEGV,
        "USR2" => libc::SIGUSR2,
        "PIPE" => libc::SIGPIPE,
        "ALRM" => libc::SIGALRM,
        "TERM" => libc::SIGTERM,
        "STKFLT" => libc::SIGSTKFLT,
        "CHLD" | "CLD" => libc::SIGCHLD,
        "CONT" => libc::SIGCONT,
        "STOP" => libc::SIGSTOP,
        "TSTP" => libc::SIGTSTP,
        "TTIN" => libc::SIGTTIN,
        "TTOU" => libc::SIGTTOU,
        "URG" => libc::SIGURG,
        "XCPU" => libc::SIGXCPU,
        "XFSZ" => libc::SIGXFSZ,
        "VTALRM" => libc::SIGVTALRM,
        "PROF" => libc::SIGPROF,
        "WINCH" => libc::SIGWINCH,
        "IO" | "POLL" => libc::SIGIO,
        "PWR" => libc::SIGPWR,
        "SYS" => libc::SIGSYS,
        _ => return fail(format!("invalid signal {name}")),
    };
    Ok(n)
}

/// Global CLI settings shared by command dispatch and error reporting.
struct Flags {
    root: PathBuf,
    log: Option<PathBuf>,
    format: String,
    debug: bool,
}

impl Flags {
    /// Writes a diagnostic to the requested log file, falling back to stderr on error.
    fn log(&self, level: &str, text: &str) {
        let message = if self.format == "json" {
            json!({"level":level,"msg":text,"time":timestamp()}).to_string()
        } else if level == "warning" {
            format!("runkl: warning: {text}")
        } else {
            format!("runkl: {text}")
        };
        if let Some(path) = &self.log {
            match OpenOptions::new()
                .append(true)
                .create(true)
                .open(path)
                .and_then(|mut f| writeln!(f, "{message}"))
            {
                Ok(()) => {
                    // conmon relays create failures from stderr when Podman cannot
                    // decode a runtime log containing multiple JSON records.
                    if level == "error" {
                        eprintln!("runkl: {text}");
                    }
                    return;
                }
                Err(err) => eprintln!("runkl: cannot write {}: {err}", path.display()),
            }
        }
        eprintln!("{message}");
    }
}

/// Formats the current UTC time for proxy and CLI diagnostic records.
fn timestamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::gmtime_r(&seconds, &mut tm) };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Prints instances sorted by ID and skips entries that disappear during the scan.
fn list(root: &Path, format: &str, quiet: bool) -> io::Result<()> {
    if !matches!(format, "table" | "json") {
        return fail("list format must be table or json");
    }
    let uid = unsafe { libc::geteuid() };
    let owner = if uid == 0 {
        "root".into()
    } else {
        uid.to_string()
    };
    let mut rows = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let id = name
            .to_str()
            .ok_or_else(|| io::Error::other("invalid state directory"))?;
        if state::is_staging(id) {
            continue;
        }
        let read = (|| -> io::Result<Value> {
            let node = Container::lookup(root, id)?;
            let public = node.public()?;
            let rec = node.record()?;
            Ok(json!({
                "id": id,
                "pid": public["pid"],
                "status": public["status"],
                "bundle": public["bundle"],
                "created": rec.created,
                "owner": owner,
            }))
        })();
        match read {
            Ok(row) => rows.push(row),
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        }
    }
    rows.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    if quiet {
        for row in rows {
            println!("{}", row["id"].as_str().unwrap());
        }
    } else if format == "json" {
        println!("{}", serde_json::to_string(&rows)?);
    } else {
        println!("ID\tPID\tSTATUS\tBUNDLE\tCREATED\tOWNER");
        for r in rows {
            println!(
                "{}\t{}\t{}\t{}\t{}\t{}",
                r["id"].as_str().unwrap(),
                r["pid"],
                r["status"].as_str().unwrap(),
                r["bundle"].as_str().unwrap(),
                r["created"].as_str().unwrap_or(""),
                r["owner"].as_str().unwrap()
            );
        }
    }
    Ok(())
}

/// Reads an inline option value or advances the argument cursor to the next value.
fn option_value(
    args: &[String],
    position: &mut usize,
    inline: Option<&str>,
    name: &str,
) -> io::Result<String> {
    if let Some(v) = inline {
        return Ok(v.to_owned());
    }
    *position += 1;
    args.get(*position)
        .cloned()
        .ok_or_else(|| io::Error::other(format!("{name} requires a value")))
}

/// Describes the subset of OCI the runtime accepts and enforces.
fn features() -> Value {
    let caps: Vec<_> = config::CAPABILITIES
        .iter()
        .filter(|name| **name != "SYS_PTRACE")
        .map(|c| format!("CAP_{c}"))
        .collect();
    let hooks: Vec<_> = hooks::STAGES
        .iter()
        .map(|stage| stage.name())
        .filter(|name| *name != "createContainer")
        .collect();
    let namespaces: Vec<_> = runkl_protocol::spec::NAMESPACE_TYPES
        .iter()
        .map(|(name, _, _)| name)
        .collect();
    json!({
        "ociVersionMin":config::OCI_VERSION_MIN,
        "ociVersionMax":config::OCI_VERSION_MAX,
        "hooks":hooks,
        "annotations":{"org.asterinas.runkl.host-create-container":"true enables provisional execution in the host environment"},
        "mountOptions":config::mount_options(),
        "linux":{
            "namespaces":namespaces,
            "capabilities":caps,
            "cgroup":{"v1":false,"v2":true,"systemd":false},
            "seccomp":{"enabled":false},
            "apparmor":{"enabled":false},
            "selinux":{"enabled":false}
        }
    })
}

/// Dispatches a public command and returns its shell exit code. State operations
/// use a directory descriptor pinned for the duration of this invocation.
fn cli(args: &[String], flags: &mut Flags) -> io::Result<i32> {
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        let (flag, val) = args[i]
            .split_once('=')
            .map_or((args[i].as_str(), None), |(k, v)| (k, Some(v)));
        match flag {
            "-v" | "--version" => {
                println!(
                    "runkl version {}\nspec: {}",
                    env!("CARGO_PKG_VERSION"),
                    config::OCI_VERSION_MAX
                );
                return Ok(0);
            }
            "-h" | "--help" => {
                println!("{HELP}");
                return Ok(0);
            }
            "--root" => flags.root = option_value(args, &mut i, val, flag)?.into(),
            "--log" => flags.log = Some(option_value(args, &mut i, val, flag)?.into()),
            "--log-format" => {
                flags.format = option_value(args, &mut i, val, flag)?;
                if !matches!(flags.format.as_str(), "text" | "json") {
                    return fail("invalid log format");
                }
            }
            // Podman asks conmon to pass this when --cgroups=disabled. The
            // bridge's private carrier cgroup is independent of OCI limits.
            "--cgroup-manager" => {
                if option_value(args, &mut i, val, flag)? != "disabled" {
                    return fail("only --cgroup-manager disabled is supported");
                }
            }
            "--debug" if val.is_none() => flags.debug = true,
            _ => return fail(format!("unsupported global option {flag}")),
        }
        i += 1;
    }
    let cmd = args.get(i).ok_or_else(|| io::Error::other(HELP))?.as_str();
    i += 1;
    if flags.debug {
        flags.log("debug", cmd);
    }
    if cmd == "features" && i == args.len() {
        println!("{}", features());
        return Ok(0);
    }
    let mut options = Options::default();
    let mut positional = Vec::new();
    let mut format = "table".to_owned();
    let (mut quiet, mut force, mut all) = (false, false, false);
    while i < args.len() {
        let (flag, val) = args[i]
            .split_once('=')
            .map_or((args[i].as_str(), None), |(k, v)| (k, Some(v)));
        match (cmd, flag) {
            ("create" | "run", "--bundle" | "-b") => {
                options.bundle = Some(option_value(args, &mut i, val, flag)?.into())
            }
            ("create" | "run", "--pid-file") => {
                options.pidfile = Some(option_value(args, &mut i, val, flag)?.into())
            }
            ("create" | "run", "--console-socket") => {
                options.console = Some(option_value(args, &mut i, val, flag)?.into())
            }
            ("run", "--detach" | "-d") if val.is_none() => options.detach = true,
            ("list", "--format" | "-f") => format = option_value(args, &mut i, val, flag)?,
            ("list", "--quiet" | "-q") if val.is_none() => quiet = true,
            ("delete", "--force" | "-f") if val.is_none() => force = true,
            ("kill", "--all" | "-a") if val.is_none() => all = true,
            (_, "--help" | "-h") => {
                println!("{HELP}");
                return Ok(0);
            }
            (_, "--") => {
                positional.extend(args[i + 1..].iter().map(String::as_str));
                break;
            }
            _ if flag.starts_with('-') => return fail(format!("unsupported {cmd} option {flag}")),
            _ => positional.push(args[i].as_str()),
        }
        i += 1;
    }
    let root_dir = state::root(&flags.root)?;
    use std::os::fd::AsRawFd;
    // Pin the exact inode whose owner and mode were verified. The final dot
    // lets O_NOFOLLOW validate a directory beneath the procfs fd symlink.
    let root = PathBuf::from(format!("/proc/self/fd/{}/.", root_dir.as_raw_fd()));
    match (cmd, positional.as_slice()) {
        ("list", []) => list(&root, &format, quiet)?,
        ("create", [id]) => {
            lifecycle::create(
                &root,
                id,
                &options,
                lifecycle::ConsolePolicy::Detached,
                flags,
            )?;
        }
        ("run", [id]) => return lifecycle::run(&root, id, &options, flags),
        ("delete", [id]) => lifecycle::delete(
            &root,
            id,
            if force {
                lifecycle::DeleteMode::Force
            } else {
                lifecycle::DeleteMode::Normal
            },
        )?,
        ("start", [id]) => lifecycle::start(&Container::lookup(&root, id)?, &root, id)?,
        ("state", [id]) => println!(
            "{}",
            serde_json::to_string_pretty(&Container::lookup(&root, id)?.public()?)?
        ),
        ("kill", [id] | [id, _]) => {
            let sig = signal(positional.get(1).copied().unwrap_or("TERM"))?;
            if all && sig != libc::SIGKILL {
                return fail("--all currently supports only KILL");
            }
            lifecycle::kill(&Container::lookup(&root, id)?, sig)?;
        }
        _ => {
            return fail(format!(
                "unsupported command or arguments: {cmd} (see runkl --help)"
            ));
        }
    }
    Ok(0)
}

/// Selects CLI or PID-proxy mode. An internal proxy failure yields exit code 255.
fn main() {
    let args: Vec<_> = match std::env::args_os()
        .skip(1)
        .map(|s| s.into_string())
        .collect::<Result<_, _>>()
    {
        Ok(v) => v,
        Err(_) => {
            eprintln!("runkl: arguments must be valid UTF-8");
            std::process::exit(1);
        }
    };
    if let [mode, parent, stage, cwd, lease] = args.as_slice()
        && mode == "--internal-host-hook"
    {
        let result = parent.parse().map_err(io::Error::other).and_then(|parent| {
            hooks::supervise(
                parent,
                stage,
                cwd.parse().map_err(io::Error::other)?,
                lease.parse().map_err(io::Error::other)?,
            )
        });
        if let Err(err) = result {
            eprintln!("runkl: {err}");
            std::process::exit(1);
        }
        return;
    }
    if args.first().is_some_and(|arg| arg == "--internal-proxy") {
        let raw = args
            .get(1)
            .and_then(|v| v.parse::<i32>().ok())
            .filter(|&v| v >= 3);
        let result = raw
            .ok_or_else(|| io::Error::other("missing proxy descriptor"))
            .and_then(|socket| {
                let disk = args
                    .get(2)
                    .and_then(|v| v.parse::<i32>().ok())
                    .filter(|&fd| fd >= 3 && fd != socket)
                    .ok_or_else(|| io::Error::other("missing disk descriptor"))?;
                let directory = args
                    .get(3)
                    .map(|arg| {
                        arg.parse::<i32>()
                            .ok()
                            .filter(|&fd| fd >= 3 && fd != socket && fd != disk)
                            .ok_or_else(|| {
                                io::Error::other("invalid publication directory descriptor")
                            })
                    })
                    .transpose()?;
                proxy::run(socket, disk, directory)
            });
        proxy::finish(result.unwrap_or(255 << 8));
    }
    let mut flags = Flags {
        root: "/run/runkl".into(),
        log: None,
        format: "text".into(),
        debug: false,
    };
    match cli(&args, &mut flags) {
        Ok(status) => std::process::exit(status),
        Err(err) => {
            flags.log("error", &err.to_string());
            std::process::exit(1);
        }
    }
}
