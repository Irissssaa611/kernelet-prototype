// SPDX-License-Identifier: MPL-2.0

//! The host manages container IDs, instance records and requests to the PID proxy.
//!
//! A lock on the runtime root serializes publication and retirement of IDs.
//! A separate instance lock serializes lifecycle changes. Callers keep the instance
//! directory open so ID reuse cannot redirect an outstanding operation.

use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
            net::UnixStream,
        },
    },
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    fail,
    ipc::{self, Action},
    unix,
};

/// Obtains a fresh host-generated UUID for an instance or temporary filename.
fn token() -> io::Result<String> {
    Ok(fs::read_to_string("/proc/sys/kernel/random/uuid")?
        .trim()
        .to_owned())
}

/// Writes and syncs a private sibling file, then renames it over the destination.
pub(crate) fn atomic_file(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let tmp = parent.join(format!(".runkl-{}", token()?));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    let result = file
        .write_all(data)
        .and_then(|_| file.sync_all())
        .and_then(|_| fs::rename(&tmp, path))
        .and_then(|_| File::open(parent)?.sync_all());
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// Opens a directory handle, rejecting a symlink at the final path component.
fn directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

/// Applies the requested advisory lock operation to an open file description.
fn lock(file: &File, flags: i32) -> io::Result<()> {
    unix::check(unsafe { libc::flock(file.as_raw_fd(), flags) })?;
    Ok(())
}

const STAGING: &str = "@staging";

/// Identifies the runtime staging directory when enumerating container IDs.
pub(crate) fn is_staging(name: &str) -> bool {
    name == STAGING
}

/// Opens the runtime-owned lock file; a manager can leave the containing directory readable.
fn root_lock(root: &Path) -> io::Result<File> {
    private_lock(&root.join("@lock"))
}

/// Creates an owner-only lock or validates the lock already installed by another CLI.
fn private_lock(path: &Path) -> io::Result<File> {
    match OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(file) => Ok(file),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => private_file(path),
        Err(e) => Err(e),
    }
}

/// The current runtime user exclusively controls state and locks.
fn require_private(file: &File, regular: bool) -> io::Result<()> {
    let meta = file.metadata()?;
    if meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o077 != 0
        || if regular {
            !meta.is_file()
        } else {
            !meta.is_dir()
        }
    {
        return fail(
            "runkl instance state and lock files must be private and owned by the runtime user",
        );
    }
    Ok(())
}

/// Pins the inode and verifies its ownership and type before any file read or lock.
pub(crate) fn private_file(path: &Path) -> io::Result<File> {
    let handle = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_NOFOLLOW)
        .open(path)?;
    require_private(&handle, true)?;
    File::open(format!("/proc/self/fd/{}", handle.as_raw_fd()))
}

/// pidfd_open uses the calling process namespace, while /proc/PID is relative
/// to the procfs mount. Their PID-1 namespace inodes must agree.
fn pid_namespace() -> io::Result<u64> {
    let own = fs::metadata("/proc/self/ns/pid")?.ino();
    if fs::metadata("/proc/1/ns/pid")?.ino() != own {
        return fail("runkl requires procfs mounted for the current PID namespace");
    }
    Ok(own)
}

/// Opens or creates the runtime root and checks its owner and write permissions.
pub(crate) fn root(path: &Path) -> io::Result<File> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let dir = directory(path)?;
    let meta = dir.metadata()?;
    if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o022 != 0 {
        return fail("runtime root must be owned by the caller without group/world write access");
    }
    Ok(dir)
}

/// Checks that an ID fits in one directory entry and uses the allowed ASCII characters.
fn check_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.len() > 255
        || matches!(id, "." | "..")
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_+-.".contains(&c))
    {
        return fail("invalid OCI container ID");
    }
    Ok(())
}

/// Reads the process start time in host clock ticks from field 22 of `/proc/PID/stat`.
pub(crate) fn birth(pid: u32) -> io::Result<String> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
    // The suffix following comm's closing parenthesis starts at field 3.
    const STARTTIME_INDEX: usize = 22 - 3;
    stat.rsplit_once(')')
        .and_then(|(_, fields)| fields.split_whitespace().nth(STARTTIME_INDEX))
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other("invalid /proc start time"))
}

/// OCI lifecycle state stored in the record and reported by the public CLI.
#[derive(Clone, Copy, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ContainerStatus {
    Creating,
    Created,
    Running,
    Stopped,
}

impl std::fmt::Display for ContainerStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Creating => "creating",
            Self::Created => "created",
            Self::Running => "running",
            Self::Stopped => "stopped",
        })
    }
}

/// Persistent state for an instance. Optional fields appear when their events occur.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContainerRecord {
    pub id: String,
    pub bundle: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_identity: Option<(u64, u64)>,
    pub oci_version: String,
    pub created: String,
    pub instance: String,
    pub proxy: u32,
    pub status: ContainerStatus,
    boot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pid_namespace: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub birth: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    annotations: Option<BTreeMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wait_status: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub stream_errors: BTreeMap<String, String>,
}

/// Returns a pidfd when the recorded proxy still exists and matches its saved boot and start time.
pub(crate) fn live_proxy(
    node: &Container,
    record: &ContainerRecord,
) -> io::Result<Option<OwnedFd>> {
    let pid = record.proxy;
    if pid == 0 {
        return Ok(None);
    };
    // An operator can put --root on persistent storage. PID and start ticks
    // identify a process only within the same host boot.
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    if record.boot != boot.trim() {
        return Ok(None);
    }
    let ns = pid_namespace()?;
    if record.pid_namespace.is_some_and(|saved| saved != ns) {
        return fail("runkl state belongs to another PID namespace");
    }
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0u32) } as RawFd;
    if raw < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        // A session can retain its leader's numeric PID after the leader is
        // reaped. pidfd_open then returns EINVAL because no task owns that PID.
        if err.raw_os_error() == Some(libc::EINVAL) {
            match birth(pid) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
                Ok(value) if record.birth.as_deref() != Some(value.as_str()) => return Ok(None),
                _ => (),
            }
        }
        return Err(err);
    }
    // SAFETY: successful pidfd_open returned a fresh descriptor, transferred exactly once.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    match birth(pid) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
        Ok(value) if record.birth.as_deref() != Some(value.as_str()) => return Ok(None),
        _ => (),
    }
    if unix::readable(raw, Duration::ZERO)? {
        return Ok(None);
    }
    if record.pid_namespace.is_none() {
        // Legacy records have no namespace cookie. A live runkl proxy also
        // keeps its private instance directory as its working directory.
        let cwd = fs::metadata(format!("/proc/{pid}/cwd"))?;
        let dir = node.dir.metadata()?;
        if (dir.dev(), dir.ino()) != (cwd.dev(), cwd.ino()) {
            return fail("cannot authenticate legacy runkl proxy");
        }
    }
    Ok(Some(fd))
}

/// An open instance directory used for state and control socket lookups across ID reuse.
pub(crate) struct Container {
    dir: File,
    path: PathBuf,
}

/// Opens the private staging area while the caller holds the exclusive root lock.
/// Creation publishes directories from here, and retirement moves them back here for removal.
fn staging(root: &Path) -> io::Result<Container> {
    let path = root.join(STAGING);
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e),
    }
    Container::open(&path)
}

/// Removes a directory tree, treating an already absent tree as success.
fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Discards leftover staging data for an ID under the exclusive root lock.
pub(crate) fn clean_unpublished(root: &Path, id: &str) -> io::Result<()> {
    check_id(id)?;
    let guard = root_lock(root)?;
    lock(&guard, libc::LOCK_EX)?;
    match Container::open(&root.join(STAGING)) {
        Ok(stage) => remove_if_present(&stage.path.join(id)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

impl Container {
    /// Returns the path through the pinned instance descriptor.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Pins the instance directory and constructs a path through its open descriptor.
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let dir = directory(path)?;
        require_private(&dir, false)?;
        let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        Ok(Self { dir, path })
    }

    /// Finds a published instance under the shared root lock and returns a handle to its directory.
    pub(crate) fn lookup(root: &Path, id: &str) -> io::Result<Self> {
        check_id(id)?;
        let guard = root_lock(root)?;
        lock(&guard, libc::LOCK_SH)?;
        let node = Self::open(&root.join(id))?;
        private_file(&node.path.join("operation.lock"))?;
        Ok(node)
    }

    /// Reserves an unused ID by publishing its saved config and initial `creating` record together.
    /// The returned file holds the operation lock for the rest of create.
    pub(crate) fn reserve(
        root: &Path,
        id: &str,
        bundle: &Path,
        pinned_bundle: &File,
        cfg: &Value,
    ) -> io::Result<(Self, File)> {
        check_id(id)?;
        let guard = root_lock(root)?;
        lock(&guard, libc::LOCK_EX)?;
        let final_path = root.join(id);
        if final_path.try_exists()? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "container ID is already reserved",
            ));
        }

        let pinned_meta = pinned_bundle.metadata()?;
        let bundle = bundle
            .to_str()
            .ok_or_else(|| io::Error::other("OCI state requires a UTF-8 bundle path"))?;
        let stage = staging(root)?;
        let path = stage.path.join(id);
        remove_if_present(&path)?;
        fs::DirBuilder::new().mode(0o700).create(&path)?;

        let init = || {
            let node = Self::open(&path)?;
            let operation = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(path.join("operation.lock"))?;
            lock(&operation, libc::LOCK_EX)?;
            let record = ContainerRecord {
                id: id.into(),
                bundle: bundle.into(),
                bundle_identity: Some((pinned_meta.dev(), pinned_meta.ino())),
                oci_version: serde_json::from_value(cfg["ociVersion"].clone())?,
                created: crate::timestamp(),
                instance: token()?,
                proxy: 0,
                status: ContainerStatus::Creating,
                pid_namespace: Some(pid_namespace()?),
                boot: fs::read_to_string("/proc/sys/kernel/random/boot_id")?
                    .trim()
                    .into(),
                birth: None,
                annotations: serde_json::from_value(cfg["annotations"].clone())?,
                wait_status: None,
                failure: None,
                stream_errors: BTreeMap::new(),
            };
            atomic_file(&path.join("config.json"), &serde_json::to_vec(cfg)?)?;
            node.save(&record)?;
            fs::rename(&path, &final_path)?;
            if let Err(err) = stage
                .dir
                .sync_all()
                .and_then(|_| File::open(root)?.sync_all())
            {
                // Root lookup is still locked. Unpublish the incomplete reservation
                // so the common cleanup path removes it before a caller can find it.
                fs::rename(&final_path, &path)?;
                return Err(err);
            }
            Ok((node, operation))
        };

        let result = init();
        if result.is_err() {
            remove_if_present(&path)?;
        }
        result
    }

    /// Checks that the ID still names this directory, then moves it out of public view for removal.
    pub(crate) fn retire(&self, root: &Path, id: &str) -> io::Result<()> {
        let guard = root_lock(root)?;
        lock(&guard, libc::LOCK_EX)?;
        let path = root.join(id);
        let original = self.dir.metadata()?;
        let current = fs::symlink_metadata(&path)?;
        if current.ino() != original.ino() || current.dev() != original.dev() {
            return fail("container ID has been replaced");
        }
        let stage = staging(root)?;
        let target = stage.path.join(id);
        fs::rename(path, &target)?;
        File::open(root)?.sync_all()?;
        stage.dir.sync_all()?;
        fs::remove_dir_all(target)?;
        stage.dir.sync_all()
    }

    /// Takes the exclusive instance lock and rechecks the record after acquiring the lock.
    pub(crate) fn operation(&self) -> io::Result<File> {
        let f = private_file(&self.path.join("operation.lock"))?;
        lock(&f, libc::LOCK_EX)?;
        self.record()?;
        Ok(f)
    }

    /// Locks start separately so force-delete can cancel an outstanding start or poststart hook.
    pub(crate) fn start_guard(&self) -> io::Result<File> {
        let file = private_lock(&self.path.join("start.lock"))?;
        lock(&file, libc::LOCK_EX | libc::LOCK_NB)?;
        Ok(file)
    }

    /// Reads the private lifecycle record and checks its identity and status fields.
    pub(crate) fn record(&self) -> io::Result<ContainerRecord> {
        let record: ContainerRecord =
            serde_json::from_reader(private_file(&self.path.join("state.json"))?)?;
        if record.instance.len() != 36
            || !record
                .instance
                .bytes()
                .all(|c| c.is_ascii_hexdigit() || c == b'-')
        {
            return fail("invalid saved runkl instance token");
        }
        Ok(record)
    }

    /// Reads the bundle configuration saved at reservation time.
    pub(crate) fn config(&self) -> io::Result<Value> {
        Ok(serde_json::from_reader(private_file(
            &self.path.join("config.json"),
        )?)?)
    }

    /// Atomically replaces this instance's private lifecycle record.
    pub(crate) fn save(&self, record: &ContainerRecord) -> io::Result<()> {
        atomic_file(&self.path.join("state.json"), &serde_json::to_vec(record)?)
    }

    /// Builds OCI state from the private record, creator lock and proxy liveness.
    /// An active create may have no proxy yet. A lost proxy otherwise makes the instance appear stopped.
    pub(crate) fn effective_state(&self) -> io::Result<(ContainerRecord, ContainerStatus)> {
        let mut record = self.record()?;
        let mut creator_active = false;
        if record.status == ContainerStatus::Creating && record.proxy == 0 {
            let guard = private_file(&self.path.join("operation.lock"))?;
            match lock(&guard, libc::LOCK_EX | libc::LOCK_NB) {
                Ok(()) => record = self.record()?,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => creator_active = true,
                Err(e) => return Err(e),
            }
        }
        let mut status = record.status;
        if !creator_active
            && status != ContainerStatus::Stopped
            && live_proxy(self, &record)?.is_none()
        {
            status = ContainerStatus::Stopped;
        }
        Ok((record, status))
    }

    /// Renders the OCI state visible to callers, resolving the identity of a live proxy first.
    pub(crate) fn public(&self) -> io::Result<Value> {
        let (record, status) = self.effective_state()?;
        let pid = if status == ContainerStatus::Stopped {
            0
        } else {
            record.proxy
        };
        let mut result = json!({"ociVersion":record.oci_version, "id":record.id, "bundle":record.bundle, "status":status, "pid":pid});
        if let Some(a) = record.annotations {
            result["annotations"] = json!(a);
        }
        Ok(result)
    }

    /// Sends a lifecycle request with the instance token and waits for the proxy to reply.
    /// A start request can wait for a hook that has no timeout.
    pub(crate) fn request(&self, action: Action) -> io::Result<()> {
        let mut sock = UnixStream::connect(self.path.join("proxy.sock"))?;
        let timeout = Some(Duration::from_secs(60));
        // A start hook can legitimately exceed a minute or run without an
        // explicit timeout. Proxy termination still wakes the blocked caller.
        if action != Action::Start {
            sock.set_read_timeout(timeout)?;
        }
        sock.set_write_timeout(timeout)?;
        let command = ipc::Command {
            token: self.record()?.instance,
            action,
        };
        ipc::send(&mut sock, &serde_json::to_value(command)?)?;
        ipc::response(&mut sock)?;
        Ok(())
    }
}
