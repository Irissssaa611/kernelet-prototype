// SPDX-License-Identifier: MPL-2.0

//! Keep the writable layer with its manager object, independently of the OCI task.

use std::{
    fs::{File, OpenOptions},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
};

use serde_json::Value;

use crate::{bundle, config, state, unix};

const IMAGE: &std::ffi::CStr = c"runkl-root.ext2";

/// Directory templates are also read by the developer workflow before a cold start.
#[derive(serde::Deserialize)]
struct Directories<'a> {
    docker: &'a str,
    podman: &'a str,
    containerd: &'a str,
}

/// The supported rootful managers remove these directories with the container.
/// A standalone OCI bundle supplies no such lifetime by default.
fn owner(id: &str, cfg: &Value) -> io::Result<Option<PathBuf>> {
    let directories: Directories = serde_json::from_str(include_str!("owners.json"))?;
    let annotations = &cfg["annotations"];
    if let Some(value) = annotations.get("org.asterinas.runkl.snapshot") {
        if value != "managed" {
            return Err(config::invalid("unsupported snapshot owner"));
        }
        return Ok(Some(directories.containerd.replace("{id}", id).into()));
    }
    if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(None);
    }
    if annotations["io.container.manager"] == "libpod"
        && annotations["org.asterinas.runkl.profile"] == "isolated-alpine"
    {
        return Ok(Some(directories.podman.replace("{id}", id).into()));
    }
    let docker = PathBuf::from(directories.docker.replace("{id}", id));
    let hosts = docker.join("hosts");
    if cfg["mounts"].as_array().is_some_and(|mounts| {
        mounts.iter().any(|m| {
            m["destination"] == "/etc/hosts"
                && m["source"].as_str().map(Path::new) == Some(hosts.as_path())
        })
    }) {
        return Ok(Some(docker));
    }
    Ok(None)
}

fn open_directory(path: &Path) -> io::Result<File> {
    let dir = bundle::open_path(
        libc::AT_FDCWD,
        path.as_os_str(),
        libc::O_DIRECTORY | libc::O_RDONLY,
        libc::RESOLVE_NO_SYMLINKS,
    )?;
    let meta = dir.metadata()?;
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(config::invalid(
            "snapshot directory must be controlled by root",
        ));
    }
    Ok(dir)
}

const ATTEMPT: &str = "runkl-attempt.json";

/// Only the developer workflow registers an attempt before launching the manager.
/// Pin its directory through task deletion so a replacement cannot inherit this result.
pub(crate) struct Attempt {
    directory: File,
    id: String,
}

impl Attempt {
    pub(crate) fn open(id: &str, cfg: &Value) -> io::Result<Option<Self>> {
        let Some(path) = owner(id, cfg)? else {
            return Ok(None);
        };
        let directory = open_directory(&path)?;
        let marker = Path::new(&bundle::handle_path(&directory)).join(ATTEMPT);
        let file = match state::private_file(&marker) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        let attempt: Value = runkl_protocol::spec::read_json(file)?;
        if attempt["Status"] != "starting" {
            return Ok(None);
        }
        let id = config::text(&attempt["Attempt"])?.to_owned();
        Ok(Some(Self { directory, id }))
    }

    /// This record survives manager cleanup of the task-local runtime directory.
    /// Only a decoded EXIT after guest writeback can publish it.
    pub(crate) fn confirm(&self, raw: i32) -> io::Result<()> {
        let result = serde_json::json!({"Attempt": self.id, "Status": "exited", "WaitStatus": raw});
        let marker = Path::new(&bundle::handle_path(&self.directory)).join(ATTEMPT);
        state::atomic_file(&marker, &serde_json::to_vec(&result)?)
    }
}

enum Owner {
    Standalone,
    NewManaged { directory: File },
    ExistingManaged,
}

/// A new managed disk stays anonymous until the create transaction commits.
/// A reused image is never reformatted or unlinked here.
pub(super) struct Snapshot {
    file: File,
    owner: Owner,
}

impl Snapshot {
    /// The caller has already validated the ID when reserving the OCI instance.
    pub(super) fn open(id: &str, cfg: &Value, state: &Path) -> io::Result<Self> {
        let Some(path) = owner(id, cfg)? else {
            return Ok(Self {
                file: super::private_file(&state.join(super::DISK))?,
                owner: Owner::Standalone,
            });
        };
        let dir = open_directory(&path)?;
        // Serialize first publication even across independent runtime state roots.
        dir.try_lock()?;
        let image = Path::new(&bundle::handle_path(&dir))
            .join(std::ffi::OsStr::from_bytes(IMAGE.to_bytes()));
        let (file, owner) = match state::private_file(&image) {
            Ok(pin) => {
                if pin.metadata()?.nlink() != 1 {
                    return Err(config::invalid("snapshot image has unexpected hard links"));
                }
                (
                    OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(bundle::handle_path(&pin))?,
                    Owner::ExistingManaged,
                )
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let disk = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .mode(0o600)
                    .custom_flags(libc::O_TMPFILE)
                    .open(bundle::handle_path(&dir))?;
                (disk, Owner::NewManaged { directory: dir })
            }
            Err(e) => return Err(e),
        };
        // The bridge passes this same open file description to the endovisor.
        file.try_lock()?;
        Ok(Self { file, owner })
    }

    pub(super) fn file(&self) -> &File {
        &self.file
    }

    pub(super) fn is_fresh(&self) -> bool {
        !matches!(self.owner, Owner::ExistingManaged)
    }

    pub(super) fn publication_directory(&self) -> Option<&File> {
        match &self.owner {
            Owner::NewManaged { directory } => Some(directory),
            _ => None,
        }
    }
}

/// The proxy inherits both locks. A disconnected creator cannot leave a link
/// behind before CommitCreate, or interrupt publication once it has begun.
pub(crate) struct Publication {
    pub(crate) directory: File,
    pub(crate) file: File,
}

impl Publication {
    pub(crate) fn publish(self) -> io::Result<()> {
        let dir = &self.directory;
        self.file.sync_all()?;
        // SAFETY: both descriptors are pinned and both strings are terminated.
        unix::check(unsafe {
            libc::linkat(
                self.file.as_raw_fd(),
                c"".as_ptr(),
                dir.as_raw_fd(),
                IMAGE.as_ptr(),
                libc::AT_EMPTY_PATH,
            )
        })?;
        if let Err(err) = dir.sync_all() {
            if let Err(cleanup) = self.unpublish(dir) {
                return Err(io::Error::other(format!(
                    "{err}; removing new disk: {cleanup}"
                )));
            }
            return Err(err);
        }
        Ok(())
    }

    fn unpublish(&self, dir: &File) -> io::Result<()> {
        let path = Path::new(&bundle::handle_path(dir))
            .join(std::ffi::OsStr::from_bytes(IMAGE.to_bytes()));
        let published = std::fs::symlink_metadata(&path)?;
        let expected = self.file.metadata()?;
        if (published.dev(), published.ino()) != (expected.dev(), expected.ino()) {
            return Err(config::invalid("published root disk changed during create"));
        }
        std::fs::remove_file(path)?;
        dir.sync_all()
    }
}
