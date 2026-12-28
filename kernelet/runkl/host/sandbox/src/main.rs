// SPDX-License-Identifier: MPL-2.0

//! Linux helper that the PID proxy invokes to boot or delete an endovisor sandbox.
//! During startup the helper registers the sandbox under a durable instance key,
//! then forks and reaps the vCPU carrier. The endovisor keeps the registered
//! sandbox available for deletion even after the helper exits.
//!
//! The `uapi` module binds each x86-64 endovisor request to its argument type.

mod placement;
mod uapi;

use std::{
    env, fs,
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Path, PathBuf},
    ptr,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use runkl_protocol::memory::{MAX_GUEST_MEMORY_BYTES, MIN_GUEST_MEMORY_BYTES};
use sha2::{Digest, Sha256};

const DIGEST_BYTES: usize = 18;
const PAGE_BYTES: u64 = 4096;
const KIND_PREFIX: &str = "runkl-";
const MAX_IMAGE: u64 = 64 << 20;

/// Random instance identity stored in the proxy's state directory and registered with the endovisor.
type Key = [u8; 16];

/// Opens a host control descriptor and checks that it implements the expected ABI.
fn endpoint() -> io::Result<File> {
    let system = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/endovisor")?;
    if uapi::version(&system)? != uapi::KLET_VERSION {
        return Err(io::Error::other("unsupported endovisor UAPI version"));
    }
    Ok(system)
}

/// Makes an immutable snapshot of the operator's image. The digest and the
/// registration ioctl refer to identical bytes even across an in-place upgrade.
fn image(path: &Path) -> io::Result<(File, String)> {
    let source = File::open(path)?;
    if !source.metadata()?.is_file() {
        return Err(io::Error::other("kernelet image must be a regular file"));
    }
    // SAFETY: the name is terminated, and this call produces a fresh descriptor.
    let fd = unsafe {
        libc::memfd_create(
            c"runkl-kernel".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: Successful memfd_create transferred a fresh descriptor to this process.
    let mut copy = unsafe { File::from_raw_fd(fd) };
    let mut source = source.take(MAX_IMAGE + 1);
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let n = source.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        if source.limit() == 0 {
            return Err(io::Error::other(
                "kernelet image exceeds endovisor's 64 MiB limit",
            ));
        }
        hash.update(&buffer[..n]);
        copy.write_all(&buffer[..n])?;
    }
    // SAFETY: all requested flags are ordinary memfd seals on our descriptor.
    if unsafe {
        libc::fcntl(
            fd,
            libc::F_ADD_SEALS,
            libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    // The kernel reads module files through a read-only descriptor with no writer.
    let pinned = File::open(format!("/proc/self/fd/{fd}"))?;
    drop(copy);
    let name = format!(
        "{KIND_PREFIX}{}",
        URL_SAFE_NO_PAD.encode(&hash.finalize()[..DIGEST_BYTES])
    );
    Ok((pinned, name))
}

/// Reuses or registers the requested image, reclaiming an inactive runkl slot if the registry is full.
/// The caller holds the device lock through sandbox creation.
fn ensure_registered_kind(system: &File, path: &Path) -> io::Result<u32> {
    let (file, name) = image(path)?;
    let kinds = uapi::kinds(system)?;
    if let Some(kind) = kinds.iter().find(|kind| kind.name == name.as_bytes()) {
        return Ok(kind.id);
    }

    let register = || uapi::register(system, &file, name.as_bytes());
    let mut result = register();
    if result
        .as_ref()
        .is_err_and(|e| e.raw_os_error() == Some(libc::ENOSPC))
    {
        // Only recycle our own content-addressed kinds. The kernel also refuses
        // unregister while a sandbox still references that slot.
        for old in kinds {
            if old.active == 0
                && old.name.len() == KIND_PREFIX.len() + (DIGEST_BYTES * 8).div_ceil(6)
                && old.name.starts_with(KIND_PREFIX.as_bytes())
                && uapi::unregister(system, old.id).is_ok()
            {
                result = register();
                break;
            }
        }
    }
    match result {
        Err(e) if e.raw_os_error() == Some(libc::EEXIST) => uapi::kinds(system)?
            .into_iter()
            .find(|kind| kind.name == name.as_bytes())
            .map(|kind| kind.id)
            .ok_or(e),
        result => result,
    }
}

/// Derive the carrier's cgroup path from its instance key, which survives reuse of an OCI ID.
fn cgroup(parent: &Path, key: &Key) -> PathBuf {
    let hex: String = key.iter().map(|n| format!("{n:02x}")).collect();
    parent.join(format!("runkl-{hex}"))
}

/// Resolves a cgroup v2 membership beneath this mount, rejecting paths outside its namespace.
fn group_parent(membership: &str) -> io::Result<PathBuf> {
    use std::path::Component;
    let relative = membership
        .strip_prefix('/')
        .ok_or_else(|| io::Error::other("invalid cgroup membership"))?;
    let relative = Path::new(relative);
    if relative
        .components()
        .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(io::Error::other(
            "cgroup membership lies outside the mounted hierarchy",
        ));
    }
    Ok(Path::new("/sys/fs/cgroup").join(relative))
}

/// Read exactly one instance key, rejecting a final symlink, a truncated key or trailing bytes.
fn read_key(path: &str) -> io::Result<Key> {
    let mut raw = Vec::new();
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?
        .take(17)
        .read_to_end(&mut raw)?;
    raw.try_into()
        .map_err(|_| io::Error::other("invalid sandbox instance key"))
}

/// Reopen the registered sandbox by key, request termination, wait for the exit
/// record and retire the registration before removing the carrier cgroup. Missing
/// registrations and cgroups allow cleanup to resume after an interrupted delete.
/// The caller owns the state directory and its key file.
fn destroy(path: &str) -> io::Result<()> {
    let key = match read_key(path) {
        Ok(key) => key,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let system = endpoint()?;
    match uapi::open_instance(&system, key) {
        Ok(sandbox) => {
            uapi::stop(&sandbox)?;
            uapi::wait_for_exit(&sandbox)?;
            uapi::retire(&sandbox)?;
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    // Serialize membership updates with every bridge, including callers using
    // another OCI state root. The same device lock protects creation below.
    rustix::fs::flock(&system, rustix::fs::FlockOperation::LockExclusive)?;
    let placement_record = Path::new(path).with_extension("placement");
    match fs::read_to_string(placement_record) {
        Ok(target) => return placement::release(&target, &key),
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    // Older instances were always created directly beneath the mount root.
    let parent = match fs::read_to_string(Path::new(path).with_extension("cgroup")) {
        Ok(membership) => group_parent(&membership)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => group_parent("/")?,
        Err(e) => return Err(e),
    };
    match fs::remove_dir(cgroup(&parent, &key)) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Parse a descriptor number or host PID passed by the proxy on the command line.
fn number(s: &str) -> io::Result<i32> {
    s.parse()
        .map_err(|_| io::Error::other("invalid descriptor or PID"))
}

/// Validated inputs inherited from the PID proxy before any other descriptor is opened.
struct RunArgs<'a> {
    image: &'a Path,
    archive: &'a Path,
    disk: File,
    instance: &'a Path,
    cgroup_path: &'a str,
    cid: u32,
    control: u32,
    io: u32,
    setup: OwnedFd,
    proxy_pid: i32,
    memory_bytes: u64,
}

impl<'a> RunArgs<'a> {
    /// Validates the inherited setup lock and parses the Vsock addressing parameters.
    fn parse(args: &'a [String]) -> io::Result<Self> {
        let [
            image,
            archive,
            disk,
            instance,
            cid,
            control,
            io,
            proxy,
            memory,
            tail @ ..,
        ] = args
        else {
            return Err(io::Error::other("invalid sandbox run arguments"));
        };
        let cgroup_path = match tail {
            [] => "",
            [path] => path,
            _ => return Err(io::Error::other("unexpected sandbox run arguments")),
        };
        let setup = number(
            &env::var("RUNKL_SETUP_FD").map_err(|_| io::Error::other("missing setup lock"))?,
        )?;
        let proxy_pid = number(proxy)?;
        let memory_bytes = memory.parse::<u64>().map_err(io::Error::other)?;
        if !(MIN_GUEST_MEMORY_BYTES..=MAX_GUEST_MEMORY_BYTES).contains(&memory_bytes)
            || memory_bytes % PAGE_BYTES != 0
            || proxy_pid <= 0
        {
            return Err(io::Error::other("invalid memory grant or proxy PID"));
        }
        let disk = number(disk)?;
        if disk < 3 || disk == setup {
            return Err(io::Error::other("invalid disk descriptor"));
        }
        // SAFETY: the proxy transfers one distinct descriptor across exec.
        if unsafe { libc::fcntl(disk, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fcntl validated this distinct fd transferred by the proxy to its sole owner.
        let disk = unsafe { File::from_raw_fd(disk) };
        if !disk.metadata()?.is_file() {
            return Err(io::Error::other("expected a private ext2 image"));
        }
        if setup < 3 {
            return Err(io::Error::other("invalid setup lock"));
        }
        // SAFETY: The proxy transfers the setup lock across exec. Check the descriptor
        // before constructing its sole Rust owner.
        if unsafe { libc::fcntl(setup, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fcntl validated this distinct fd transferred by the proxy to its sole owner.
        let setup = unsafe { File::from_raw_fd(setup) };
        if !setup.metadata()?.is_file() {
            return Err(io::Error::other("expected a regular setup lock file"));
        }
        Ok(Self {
            image: Path::new(image),
            archive: Path::new(archive),
            disk,
            instance: Path::new(instance),
            cgroup_path,
            setup: setup.into(),
            cid: cid.parse().map_err(io::Error::other)?,
            control: control.parse().map_err(io::Error::other)?,
            io: io.parse().map_err(io::Error::other)?,
            proxy_pid,
            memory_bytes,
        })
    }
}

/// Publishes and syncs the instance key before the first reclaimable resource is created.
fn publish_key(record_path: &Path, key: &Key) -> io::Result<()> {
    let temporary = record_path.with_extension(format!("new-{}", std::process::id()));
    let mut record = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temporary)?;
    record.write_all(key)?;
    record.sync_all()?;
    fs::hard_link(&temporary, record_path)?;
    fs::remove_file(&temporary)?;
    File::open(
        record_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new(".")),
    )?
    .sync_all()?;
    Ok(())
}

/// Starts the carrier in the bridge's current cgroup.
fn launch_carrier(sandbox: &OwnedFd) -> io::Result<libc::pid_t> {
    let exec = uapi::carrier(sandbox)?;
    // SAFETY: the child executes only async-signal-safe operations until exec.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // SAFETY: exec remains open. The executable name and empty path are
        // NUL-terminated. argv and envp both end in a null pointer and their
        // storage remains live across execveat. The child exits on failure.
        unsafe {
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0 {
                let argv = [c"runkl-carrier".as_ptr(), ptr::null()];
                libc::syscall(
                    libc::SYS_execveat,
                    exec.as_raw_fd(),
                    c"".as_ptr(),
                    argv.as_ptr(),
                    [ptr::null::<i8>()].as_ptr(),
                    libc::AT_EMPTY_PATH,
                );
            }
            libc::_exit(127);
        }
    }
    Ok(pid)
}

/// Waits for the bridge's child, retrying interrupted waits.
fn reap_carrier(pid: libc::pid_t) -> io::Result<()> {
    let mut status = 0;
    loop {
        // SAFETY: pid identifies our child and status is a writable integer.
        if unsafe { libc::waitpid(pid, &mut status, 0) } >= 0 {
            break;
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
    Ok(())
}

/// Boot the supplied image and archive on behalf of the parent proxy. Persist
/// the instance key before creating the sandbox so cleanup can find its resources.
/// Hold the inherited setup lock until the bridge has launched the carrier and left its group.
///
/// The carrier inherits the instance cgroup. The helper returns to its previous
/// cgroup, reaps the carrier, requests sandbox termination and waits for its exit
/// record. The proxy receives the workload's exit status through the guest control
/// channel. A later delete retires the registration and removes the cgroup.
fn run(args: RunArgs<'_>) -> io::Result<()> {
    let system = endpoint()?;
    // All runkl bridges use this lock from kind lookup through sandbox creation,
    // so an inactive slot cannot be recycled between those two ioctls.
    rustix::fs::flock(&system, rustix::fs::FlockOperation::LockExclusive)?;
    let kind = ensure_registered_kind(&system, args.image)?;
    let archive = File::open(args.archive)?;
    let proxy_pid = args.proxy_pid;
    // SAFETY: pidfd_open returns an owned fd or a negative errno.
    let proxy_fd = unsafe { libc::syscall(libc::SYS_pidfd_open, proxy_pid, 0) };
    if proxy_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pidfd_open returned a fresh descriptor owned by this helper.
    let proxy = unsafe { OwnedFd::from_raw_fd(proxy_fd as i32) };
    // SAFETY: getppid takes no pointers or other arguments.
    if unsafe { libc::getppid() } != proxy_pid {
        return Err(io::Error::other("proxy parent disappeared"));
    }

    let membership = fs::read_to_string("/proc/self/cgroup")?;
    let membership = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .ok_or_else(|| io::Error::other("unified cgroup required"))?;
    let mut key = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut key)?;
    let target = if args.cgroup_path.is_empty() {
        cgroup(Path::new(membership), &key)
    } else {
        PathBuf::from(args.cgroup_path)
    };
    let original = placement::enter(membership, &target, args.instance, &key)?;

    let cmdline = format!(
        "rdinit=/init console=ttyS0 loglevel=warn RUNKL_CONTROL_PORT={} RUNKL_IO_PORT={}",
        args.control, args.io
    );
    let sandbox = uapi::create(&system, kind, args.memory_bytes, cmdline.as_bytes())?;
    drop(system);
    uapi::initramfs(&sandbox, &archive)?;
    uapi::attach_block(&sandbox, &args.disk)?;
    drop(args.disk);
    match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open("imports.ext2")
    {
        Ok(imports) => uapi::attach_block(&sandbox, &imports)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => (),
        Err(e) => return Err(e),
    }
    uapi::attach_vsock(&sandbox, args.cid)?;
    uapi::manage(&sandbox, key, &proxy)?;

    let pid = launch_carrier(&sandbox)?;
    placement::join(&original)?;
    drop(args.setup);
    reap_carrier(pid)?;
    // KLET_KILL is idempotent. It also handles failure before carrier exec.
    uapi::stop(&sandbox)?;
    uapi::wait_for_exit(&sandbox)?;
    Ok(())
}

/// Dispatch a proxy launch or delete request and return a failing process status on error.
fn main() {
    let args: Vec<_> = env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") => RunArgs::parse(&args[1..]).and_then(run),
        Some("delete") if args.len() == 2 => destroy(&args[1]),
        _ => Err(io::Error::other(
            "expected run IMAGE ARCHIVE DISK_FD INSTANCE CID CONTROL_PORT IO_PORT PROXY_PID MEMORY_BYTES [CGROUP_PATH] or delete INSTANCE",
        )),
    };
    if let Err(e) = result {
        eprintln!("runkl-sandbox: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registration_name_identifies_the_immutable_image() {
        let path = env::temp_dir().join(format!("runkl-test-image-{}", std::process::id()));
        let mut source = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        source.write_all(b"first kernel").unwrap();
        let (mut first, name) = image(&path).unwrap();
        assert_eq!(name, image(&path).unwrap().1);

        source.write_all(b" replacement").unwrap();
        let (mut second, replacement_name) = image(&path).unwrap();
        fs::remove_file(path).unwrap();
        assert_ne!(name, replacement_name);
        assert!(name.len() < 32);

        let mut contents = Vec::new();
        first.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"first kernel");
        contents.clear();
        second.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"first kernel replacement");
    }
}
