// SPDX-License-Identifier: MPL-2.0

//! Trusted boot configuration prepared by the host for guest PID 1.
//!
//! The host serializes [`Spec`] into `/runkl.spec` in the per-instance initramfs.
//! A separate stream of [`RootEntry`] records describes the root filesystem
//! before PID 1 mounts the workload's filesystems and changes root.

use std::{
    collections::BTreeMap,
    io::{self, Read},
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// Maximum encoded size of the process configuration, in bytes.
pub const MAX_SPEC_BYTES: usize = 1 << 20;

/// Reads one complete JSON document up to [`MAX_SPEC_BYTES`], including whitespace.
///
/// `reader` must reach EOF at the end of the document. An extra byte or
/// invalid JSON yields [`io::ErrorKind::InvalidData`].
pub fn read_json<T: DeserializeOwned>(reader: impl Read) -> io::Result<T> {
    let mut buffer = Vec::new();
    reader
        .take(MAX_SPEC_BYTES as u64 + 1)
        .read_to_end(&mut buffer)?;
    if buffer.len() > MAX_SPEC_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "configuration exceeds 1 MiB",
        ));
    }
    serde_json::from_slice(&buffer).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Namespaces implemented by both the host validator and guest agent.
/// Each row gives the OCI name, Linux clone flag and entry beneath `/proc/self/ns`.
pub const NAMESPACE_TYPES: &[(&str, i32, &str)] = &[
    ("mount", libc::CLONE_NEWNS, "mnt"),
    ("uts", libc::CLONE_NEWUTS, "uts"),
    ("ipc", libc::CLONE_NEWIPC, "ipc"),
    ("cgroup", libc::CLONE_NEWCGROUP, "cgroup"),
];

/// Linux capability masks applied to the workload before exec.
/// The five-element array representation preserves existing boot snapshots.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(from = "[u64; 5]", into = "[u64; 5]")]
pub struct CapabilitySets {
    /// Upper bound on capabilities acquired across exec.
    pub bounding: u64,
    /// Capabilities active for privilege checks.
    pub effective: u64,
    /// Capabilities available for promotion into the effective set.
    pub permitted: u64,
    /// Candidates for inheritance across exec.
    pub inheritable: u64,
    /// Capabilities carried across an unprivileged exec.
    pub ambient: u64,
}

impl CapabilitySets {
    /// Checks the relationships between the pre-exec masks and rejects privilege
    /// gains above the requested effective set, including through setuid-root exec.
    /// An ordinary executable must receive the requested effective and permitted sets.
    ///
    /// ```
    /// use runkl_protocol::spec::CapabilitySets;
    ///
    /// let caps = CapabilitySets { bounding: 1, ..Default::default() };
    /// assert!(caps.validate(1000, false).is_err());
    /// assert!(caps.validate(1000, true).is_ok());
    /// ```
    pub fn validate(&self, uid: u32, no_new_privs: bool) -> io::Result<()> {
        let Self {
            bounding,
            effective,
            permitted,
            inheritable,
            ambient,
        } = *self;
        let invalid = |reason| io::Error::new(io::ErrorKind::InvalidInput, reason);
        if effective & !permitted != 0 || ambient & !(permitted & inheritable) != 0 {
            return Err(invalid("invalid process capability sets"));
        }
        // See capabilities(7), “Capabilities and execution of programs by root”.
        // With set-ID enabled, even a non-root child can exec a setuid-root
        // binary or interpreter in the bundle. File capability xattrs are
        // rejected by the snapshot backend.
        let after_exec = if uid == 0 || !no_new_privs {
            let caps = bounding | inheritable | ambient;
            if no_new_privs { caps & permitted } else { caps }
        } else {
            ambient
        };
        let ordinary_exec = if uid == 0 { after_exec } else { ambient };
        if ordinary_exec != effective || ordinary_exec != permitted {
            return Err(invalid(
                "ordinary exec cannot retain the requested effective and permitted capabilities",
            ));
        }
        if after_exec & !effective != 0 {
            return Err(invalid(
                "exec could grant capabilities beyond the effective set",
            ));
        }
        Ok(())
    }
}

impl From<[u64; 5]> for CapabilitySets {
    fn from([bounding, effective, permitted, inheritable, ambient]: [u64; 5]) -> Self {
        Self {
            bounding,
            effective,
            permitted,
            inheritable,
            ambient,
        }
    }
}

impl From<CapabilitySets> for [u64; 5] {
    fn from(set: CapabilitySets) -> Self {
        [
            set.bounding,
            set.effective,
            set.permitted,
            set.inheritable,
            set.ambient,
        ]
    }
}

/// Process, filesystem and hook settings consumed by the guest agent.
#[derive(Deserialize, Serialize)]
pub struct Spec {
    /// Pause after preparing mounts so the host can finish its creation hooks before chroot.
    #[serde(default)]
    pub wait_for_create_hooks: bool,
    /// Guest namespace flags to pass to `unshare`.
    pub namespace_flags: u32,
    /// Working directory inside the prepared root.
    pub cwd: String,
    /// Workload user ID.
    pub uid: u32,
    /// Primary group ID.
    pub gid: u32,
    /// File creation mask for the workload.
    pub umask: u32,
    /// Whether the child receives a controlling PTY.
    pub terminal: bool,
    /// Initial PTY size as rows and columns, when supplied for a terminal.
    #[serde(default)]
    pub console_size: Option<[u16; 2]>,
    /// Whether to mount the workload root read-only.
    pub readonly: bool,
    /// Whether to set the child’s no-new-privileges bit before exec.
    pub no_new_privs: bool,
    /// Linux capability masks in bounding, effective, permitted, inheritable and ambient order.
    pub caps: CapabilitySets,
    /// Supplementary group IDs for the child.
    pub groups: Vec<u32>,
    /// Workload argument vector. An empty vector makes start fail.
    pub args: Vec<String>,
    /// Environment entries in `KEY=value` form.
    pub env: Vec<String>,
    /// Filesystems to mount in bundle order.
    pub mounts: Vec<Mount>,
    /// Guest sysctl values to attempt after mounting procfs and before applying path policies.
    #[serde(default)]
    pub sysctl: BTreeMap<String, String>,
    /// Absolute workload paths to cover after installing the configured mounts.
    #[serde(default)]
    pub masked_paths: Vec<String>,
    /// Absolute workload paths to remount read-only after applying the masks.
    #[serde(default)]
    pub readonly_paths: Vec<String>,
    /// Resource limits as Linux resource number, soft limit and hard limit.
    pub limits: Vec<(u32, u64, u64)>,
    /// Ordered guest-side `startContainer` hooks.
    pub hooks: Vec<Hook>,
    /// OCI state passed to hooks. The guest substitutes its workload PID.
    pub state: serde_json::Value,
    /// Guest hostname to set when nonempty.
    pub hostname: String,
}

/// One guest mount after the host has parsed the OCI options.
#[derive(Deserialize, Serialize)]
pub struct Mount {
    /// Source argument for the filesystem.
    pub source: String,
    /// Absolute mount point in the workload root.
    pub dest: String,
    /// Guest filesystem type.
    pub ty: String,
    /// Linux mount flag bits.
    pub flags: u64,
    /// Comma-separated filesystem-specific mount options.
    pub data: String,
}

/// A start hook resolved inside the guest workload view.
#[derive(Deserialize, Serialize)]
pub struct Hook {
    /// Absolute executable path.
    pub path: String,
    /// Maximum runtime in seconds. Zero allows the hook to run until it exits.
    #[serde(rename = "timeout")]
    pub timeout_secs: u64,
    /// Argument vector including the optional override for `argv[0]`.
    pub args: Vec<String>,
    /// Hook environment in `KEY=value` form.
    pub env: Vec<String>,
}

/// Attributes installed by guest PID 1 after Asterinas unpacks the newc archive.
#[derive(Deserialize, Serialize)]
pub struct RootEntry {
    /// Snapshot path relative to the archive root, starting with `rootfs`.
    pub path: String,
    /// Path of the first occurrence of the same inode, if this entry is a hard link.
    pub hardlink: Option<String>,
    /// Inode type and Unix permission bits from the host.
    pub mode: u32,
    /// Numeric owner to restore.
    pub uid: u32,
    /// Numeric group to restore.
    pub gid: u32,
    /// Modification time in seconds since the Unix epoch.
    pub mtime: i64,
    /// Nanosecond component of the modification time.
    pub mtime_nsec: i64,
}
