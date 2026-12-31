// SPDX-License-Identifier: MPL-2.0

//! Podman precreate hook for the opt-in, rootful Alpine acceptance profile.
//!
//! Podman supplies the generated OCI configuration on stdin and reads the
//! adapted configuration from stdout. The profile recognizes Podman's own
//! metadata binds and mount defaults before runkl validates the bundle.

use std::{
    io,
    path::{Path, PathBuf},
};

use runkl_protocol::spec::read_json;
use serde_json::{Value, json};

const KEY: &str = "org.asterinas.runkl.profile";
const PROFILE: &str = "isolated-alpine";
const STORAGE: &str = "/run/containers/storage/overlay-containers";

/// Identifies the field that differs from the expected Podman profile.
fn unexpected(field: &str) -> io::Error {
    io::Error::other(format!("Podman bundle differs from {PROFILE} at {field}"))
}

/// Recognizes a rootful overlay userdata bind and returns its owning container directory.
fn metadata_mount(mount: &Value, leaf: &str) -> Option<PathBuf> {
    if mount["type"] != "bind" || mount["options"] != json!(["bind", "rprivate"]) {
        return None;
    }
    let source = Path::new(mount["source"].as_str()?);
    let dir = source.parent()?;
    let id = dir.parent()?;
    let name = id.file_name()?.to_str()?;
    (source.file_name()?.to_str()? == leaf
        && dir.file_name()? == "userdata"
        && id.parent()? == Path::new(STORAGE)
        && name.len() == 64
        && name.bytes().all(|c| c.is_ascii_hexdigit()))
    .then(|| id.to_owned())
}

/// Adapts an annotated libpod bundle to a private guest with its own PID and network views.
/// It removes the matching default resources and rewrites known metadata binds and mounts.
/// Other mounts pass through to runkl's usual validation.
fn apply(spec: &mut Value) -> io::Result<()> {
    if spec["annotations"][KEY] != PROFILE
        || spec["annotations"]["io.container.manager"] != "libpod"
        || spec["process"]["capabilities"] != json!({})
        || spec["process"]["noNewPrivileges"] != true
    {
        return Err(unexpected("annotations or process privileges"));
    }

    let resources = &spec["linux"]["resources"];
    // Podman omits pids for a configured unlimited default. An explicit
    // --pids-limit=-1 produces a zero limit in the same Podman release.
    let devices = json!([{"allow": false, "access": "rwm"}]);
    if resources != &json!({"devices": devices})
        && resources != &json!({"devices": devices, "pids": {"limit": 0}})
    {
        return Err(unexpected("linux.resources"));
    }
    spec["linux"].as_object_mut().unwrap().remove("resources");

    let namespaces = spec["linux"]["namespaces"]
        .as_array_mut()
        .ok_or_else(|| unexpected("namespaces"))?;
    // This profile requests a whole private guest and uses its existing PID
    // and network views. Explicit host namespace paths remain unsupported.
    namespaces.retain(|n| n != &json!({"type":"pid"}) && n != &json!({"type":"network"}));

    let mounts = spec["mounts"]
        .as_array_mut()
        .ok_or_else(|| unexpected("mounts"))?;
    let mut kept = Vec::new();
    let mut metadata_owner = None;
    for mut m in mounts.drain(..) {
        match m["destination"].as_str() {
            Some("/etc/hostname" | "/run/.containerenv") => {
                let leaf = if m["destination"] == "/etc/hostname" {
                    "hostname"
                } else {
                    ".containerenv"
                };
                let id = metadata_mount(&m, leaf).ok_or_else(|| unexpected(leaf))?;
                if metadata_owner.as_ref().is_some_and(|other| other != &id) {
                    return Err(unexpected("userdata owner"));
                }
                metadata_owner = Some(id);
                continue;
            }
            Some("/dev/shm")
                if m == json!({"destination":"/dev/shm","type":"tmpfs","source":"tmpfs","options":["rw","mode=1777","rprivate","nosuid","nodev","tmpcopyup"]}) =>
            {
                m["options"] = json!(["rw", "mode=1777", "nosuid", "nodev"]);
            }
            Some("/sys/fs/cgroup")
                if ["ro", "rw"].into_iter().any(|access|
                    m == json!({"destination":"/sys/fs/cgroup","type":"cgroup","source":"cgroup","options":["rprivate","nosuid","noexec","nodev","relatime",access]})) =>
            {
                // Podman's default system-path protection makes this mount read-only.
                // Both forms name the host cgroup mount omitted by this profile.
                continue;
            }
            _ => (),
        }
        // Preserve all other entries, including user-requested host binds.
        kept.push(m);
    }
    *mounts = kept;
    Ok(())
}

/// Reads one bounded OCI configuration from stdin and writes the adapted JSON to stdout.
fn main() -> io::Result<()> {
    let mut spec: Value = read_json(io::stdin().lock())?;
    apply(&mut spec)?;
    serde_json::to_writer(io::stdout(), &spec)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_owner_is_confined_to_overlay_storage() {
        let id = "a".repeat(64);
        for leaf in ["hostname", ".containerenv"] {
            let mount = json!({"type": "bind", "options": ["bind", "rprivate"],
                "source": format!("{STORAGE}/{id}/userdata/{leaf}")});
            assert_eq!(
                metadata_mount(&mount, leaf),
                Some(Path::new(STORAGE).join(&id))
            );
            for root in ["/tmp", "/run/containers/storage/vfs-containers"] {
                let mut other = mount.clone();
                other["source"] = json!(format!("{root}/{id}/userdata/{leaf}"));
                assert_eq!(metadata_mount(&other, leaf), None);
            }
        }
    }
}
