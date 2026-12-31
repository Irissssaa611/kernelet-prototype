// SPDX-License-Identifier: MPL-2.0

//! The host translates OCI configuration into the guest agent's boot specification.
//!
//! The specification carries process attributes, ordered mounts and guest-side
//! `startContainer` hooks. The host keeps its own copy of the bundle configuration
//! for the other hooks and for OCI state queries.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Component, Path},
};

use runkl_protocol::spec::{CapabilitySets, Hook, Mount, NAMESPACE_TYPES, Spec};
use serde::Deserialize;
use serde_json::Value;

/// Classifies malformed or unsupported bundle settings as invalid input.
pub(crate) fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}

/// Reads a JSON string suitable for passing through a C interface.
pub(crate) fn text(v: &Value) -> io::Result<&str> {
    v.as_str()
        .filter(|s| !s.contains('\0'))
        .ok_or_else(|| invalid("expected a string without NUL"))
}

/// Reads an absolute path, rejecting any parent-directory component.
pub(super) fn absolute(v: &Value) -> io::Result<&str> {
    let path = text(v)?;
    if !Path::new(path).is_absolute()
        || Path::new(path)
            .components()
            .any(|c| c == Component::ParentDir)
    {
        return Err(invalid(format!(
            "expected an absolute path without '..': {path:?}"
        )));
    }
    Ok(path)
}

/// Reads an OCI array, treating a missing or null field as an empty list.
pub(super) fn array(v: &Value) -> io::Result<&[Value]> {
    if v.is_null() {
        return Ok(&[]);
    }
    v.as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| invalid("expected an array"))
}

/// Reads OCI filesystem policy paths in order, keeping the field name in validation errors.
fn policy_paths(linux: &Value, field: &str) -> io::Result<Vec<String>> {
    array(&linux[field])
        .and_then(|paths| {
            paths
                .iter()
                .map(|entry| {
                    let path = absolute(entry)?;
                    if field == "readonlyPaths" && path.contains("..") {
                        return Err(invalid(format!("expected a path without '..': {path:?}")));
                    }
                    Ok(path.to_owned())
                })
                .collect()
        })
        .map_err(|e| invalid(format!("linux.{field}: {e}")))
}

/// Reads a boolean or uses the field's default for a missing or null value.
fn boolean(v: &Value, default: bool) -> io::Result<bool> {
    if v.is_null() {
        Ok(default)
    } else {
        v.as_bool().ok_or_else(|| invalid("expected a boolean"))
    }
}

/// Reads an unsigned 32-bit number or uses the default for a missing or null value.
fn number(v: &Value, default: u32) -> io::Result<u32> {
    if v.is_null() {
        return Ok(default);
    }
    v.as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| invalid("expected a uint32"))
}

/// Reads a UID or GID, excluding the all-ones sentinel used by Linux credential calls.
fn credential_id(value: &Value) -> io::Result<u32> {
    value
        .as_u64()
        .filter(|&n| n < u32::MAX as u64)
        .map(|n| n as u32)
        .ok_or_else(|| invalid("expected a uid or gid below UINT32_MAX"))
}

/// Checks a configuration section and rejects each listed unsupported property.
/// Other keys remain available for OCI extensions.
fn object(v: &Value, section: &str, unsupported: &[&str]) -> io::Result<()> {
    let obj = v
        .as_object()
        .ok_or_else(|| invalid(format!("expected an object at {section}")))?;
    for &field in unsupported {
        if obj.contains_key(field) {
            return Err(invalid(format!("unsupported {section}.{field}")));
        }
    }
    Ok(())
}

/// Linux capability names indexed by their stable UAPI bit number.
pub(crate) const CAPABILITIES: &[&str] = &[
    "CHOWN",
    "DAC_OVERRIDE",
    "DAC_READ_SEARCH",
    "FOWNER",
    "FSETID",
    "KILL",
    "SETGID",
    "SETUID",
    "SETPCAP",
    "LINUX_IMMUTABLE",
    "NET_BIND_SERVICE",
    "NET_BROADCAST",
    "NET_ADMIN",
    "NET_RAW",
    "IPC_LOCK",
    "IPC_OWNER",
    "SYS_MODULE",
    "SYS_RAWIO",
    "SYS_CHROOT",
    "SYS_PTRACE",
    "SYS_PACCT",
    "SYS_ADMIN",
    "SYS_BOOT",
    "SYS_NICE",
    "SYS_RESOURCE",
    "SYS_TIME",
    "SYS_TTY_CONFIG",
    "MKNOD",
    "LEASE",
    "AUDIT_WRITE",
    "AUDIT_CONTROL",
    "SETFCAP",
    "MAC_OVERRIDE",
    "MAC_ADMIN",
    "SYSLOG",
    "WAKE_ALARM",
    "BLOCK_SUSPEND",
    "AUDIT_READ",
    "PERFMON",
    "BPF",
    "CHECKPOINT_RESTORE",
];

/// Maps OCI capability names to the corresponding Linux bit mask.
fn capmask(v: &Value) -> io::Result<u64> {
    let mut mask = 0;
    for item in array(v)? {
        let name = text(item)?;
        let bit = CAPABILITIES
            .iter()
            .position(|&n| Some(n) == name.strip_prefix("CAP_"))
            .ok_or_else(|| invalid(format!("unknown capability {name}")))?;
        mask |= 1 << bit;
    }
    Ok(mask)
}

/// First OCI release advertised by runkl. All patch versions in this minor series are accepted.
pub(crate) const OCI_VERSION_MIN: &str = "1.0.0";
/// Last OCI release advertised by runkl. All patch versions in this minor series are accepted.
pub(crate) const OCI_VERSION_MAX: &str = "1.3.0";

/// Linux mount flag and requested bit value for each supported flag name.
const MOUNT_FLAGS: &[(&str, u64, bool)] = &[
    ("ro", libc::MS_RDONLY, true),
    ("rw", libc::MS_RDONLY, false),
    ("nosuid", libc::MS_NOSUID, true),
    ("suid", libc::MS_NOSUID, false),
    ("nodev", libc::MS_NODEV, true),
    ("dev", libc::MS_NODEV, false),
    ("noexec", libc::MS_NOEXEC, true),
    ("exec", libc::MS_NOEXEC, false),
    ("noatime", libc::MS_NOATIME, true),
    ("relatime", libc::MS_RELATIME, true),
    ("strictatime", libc::MS_STRICTATIME, true),
    ("nodiratime", libc::MS_NODIRATIME, true),
];

/// Lists the standalone mount option names advertised by the `features` command.
pub(crate) fn mount_options() -> Vec<&'static str> {
    MOUNT_FLAGS
        .iter()
        .map(|(name, _, _)| *name)
        .chain(["defaults", "newinstance"])
        .collect()
}

/// Translates one guest filesystem mount into Linux flags and filesystem-specific data.
/// Later options take precedence when two options select conflicting flags.
fn fs_mount(mount: &Value) -> io::Result<Mount> {
    object(mount, "mount", &["uidMappings", "gidMappings"])?;
    let destination = absolute(&mount["destination"])?;
    let kind = text(&mount["type"])?;
    if let Some(copy) = crate::workload_root::config_file_mount(mount, destination, kind)? {
        return Ok(copy);
    }
    match kind {
        "tmpfs" | "devpts" | "proc" | "sysfs" | "cgroup" | "cgroup2" | "devtmpfs" => (),
        // This request is accepted and reported to the caller; the guest skips the mount.
        "mqueue" => (),
        _ => {
            return Err(invalid(format!(
                "mount {destination}: '{kind}' requires an unsupported filesystem backend"
            )));
        }
    }
    let mut flags = 0u64;
    let mut data = Vec::new();
    for o in array(&mount["options"])? {
        let opt = text(o)?;
        if let Some((_, flag, set)) = MOUNT_FLAGS.iter().find(|(name, _, _)| *name == opt) {
            if matches!(opt, "noatime" | "relatime" | "strictatime") {
                flags &= !(libc::MS_NOATIME | libc::MS_RELATIME | libc::MS_STRICTATIME);
            }
            if *set {
                flags |= flag;
            } else {
                flags &= !flag;
            }
            continue;
        }
        if opt == "defaults" {
            continue;
        }
        let supported = match kind {
            // The guest filesystem interprets key=value data. Bare unsupported
            // mount operations such as rbind must not become filesystem data.
            "tmpfs" => opt.contains('=') && !opt.contains(','),
            "devpts" => {
                opt == "newinstance"
                    || match opt.split_once('=') {
                        Some(("mode" | "ptmxmode", val)) => {
                            u16::from_str_radix(val, 8).is_ok_and(|n| n <= 0o777)
                        }
                        Some(("gid", val)) => val.parse::<u32>().is_ok_and(|n| n < u32::MAX),
                        _ => false,
                    }
            }
            _ => false,
        };
        if !supported {
            return Err(invalid(format!("unsupported {kind} mount option {opt}")));
        }
        data.push(opt);
    }
    Ok(Mount {
        dest: Path::new(destination)
            .components()
            .collect::<std::path::PathBuf>()
            .to_str()
            .unwrap()
            .to_owned(),
        source: mount
            .get("source")
            .map(text)
            .transpose()?
            .unwrap_or(kind)
            .to_owned(),
        ty: kind.to_owned(),
        flags,
        data: data.join(","),
    })
}

/// Reads an ordered list of NUL-free strings for the guest specification.
fn strings(v: &Value) -> io::Result<Vec<String>> {
    array(v)?
        .iter()
        .map(|entry| text(entry).map(str::to_owned))
        .collect()
}

/// Builds the guest specification from the supported fields of `config.json`.
/// An omitted process leaves the argument vector empty so create can prepare the guest.
/// The host adds the instance's public state before packing the specification.
pub(crate) fn parse(config: &Value) -> io::Result<Spec> {
    object(
        config,
        "config",
        &["windows", "solaris", "vm", "zos", "freebsd", "domainname"],
    )?;
    let version = semver::Version::parse(text(&config["ociVersion"])?)
        .map_err(|_| invalid("invalid OCI semantic version"))?;
    let min = semver::Version::parse(OCI_VERSION_MIN).unwrap();
    let max = semver::Version::parse(OCI_VERSION_MAX).unwrap();
    let range = (min.major, min.minor)..=(max.major, max.minor);
    if !range.contains(&(version.major, version.minor)) {
        return Err(invalid(format!(
            "unsupported OCI version {version} (supported major/minor range is {}.{} through {}.{})",
            min.major, min.minor, max.major, max.minor
        )));
    }
    let root = &config["root"];
    object(root, "root", &[])?;
    if text(&root["path"])?.is_empty() {
        return Err(invalid("empty root.path"));
    }
    if let Some(annotations) = config.get("annotations") {
        for value in annotations
            .as_object()
            .ok_or_else(|| invalid("invalid annotations"))?
            .values()
        {
            text(value)?;
        }
    }
    if let Some(backend) = config["annotations"].get("org.asterinas.runkl.rootfs")
        && text(backend)? != "typedio-blk"
    {
        return Err(invalid(
            "unsupported rootfs backend, only typedio-blk is available",
        ));
    }
    let hooks = &config["hooks"];
    if !hooks.is_null() {
        object(hooks, "hooks", &[])?;
    }
    let bundle = BundleSettings {
        namespace_flags: validate_linux(&config["linux"])?,
        readonly: boolean(&root["readonly"], false)?,
        sysctl: config["linux"]
            .get("sysctl")
            .map(BTreeMap::deserialize)
            .transpose()
            .map_err(|e| invalid(format!("linux.sysctl: {e}")))?
            .unwrap_or_default(),
        masked_paths: policy_paths(&config["linux"], "maskedPaths")?,
        readonly_paths: policy_paths(&config["linux"], "readonlyPaths")?,
        mounts: array(&config["mounts"])?
            .iter()
            .map(fs_mount)
            .collect::<io::Result<_>>()?,
        hooks: array(&hooks["startContainer"])?
            .iter()
            .map(start_hook)
            .collect::<io::Result<_>>()?,
        hostname: config
            .get("hostname")
            .map(text)
            .transpose()?
            .unwrap_or("")
            .to_owned(),
    };
    parse_process(config.get("process"), bundle)
}

/// Validated settings shared by the whole workload, including bundles that omit `process`.
struct BundleSettings {
    namespace_flags: u32,
    readonly: bool,
    mounts: Vec<Mount>,
    sysctl: BTreeMap<String, String>,
    masked_paths: Vec<String>,
    readonly_paths: Vec<String>,
    hooks: Vec<Hook>,
    hostname: String,
}

/// Resolves the workload's explicit file mode mask or inherits the runtime's mask.
fn process_umask(value: Option<&Value>) -> io::Result<u32> {
    if let Some(value) = value {
        return value
            .as_u64()
            .filter(|mask| *mask <= 0o777)
            .map(|mask| mask as u32)
            .ok_or_else(|| invalid("process.user.umask must be an integer between 0 and 0777"));
    }
    // Reading procfs avoids changing the mask even briefly in a multithreaded runtime.
    let status = std::fs::read_to_string("/proc/self/status")?;
    let mask = status
        .lines()
        .find_map(|line| line.strip_prefix("Umask:"))
        .ok_or_else(|| invalid("missing Umask in /proc/self/status"))?;
    u32::from_str_radix(mask.trim(), 8).map_err(|_| invalid("invalid runtime umask"))
}

/// Sets the initial PTY size, defaulting omitted dimensions to 24 rows and 80 columns.
/// The PID proxy forwards subsequent host terminal resizes to the guest.
fn console_size(size: &Value) -> io::Result<[u16; 2]> {
    if !size.is_null() {
        object(size, "consoleSize", &[])?;
    }
    let dimension = |name: &str, default| {
        u16::try_from(number(&size[name], default)?)
            .map_err(|_| invalid(format!("consoleSize.{name} exceeds 65535")))
    };
    Ok([dimension("height", 24)?, dimension("width", 80)?])
}

/// Validates process attributes and adds them to the guest boot specification.
fn parse_process(process: Option<&Value>, bundle: BundleSettings) -> io::Result<Spec> {
    // OCI permits create without a process. Encode an empty argv so the agent
    // can acknowledge preparation and reject a subsequent start.
    let empty_process = serde_json::json!({"cwd":"/","user":{"uid":0,"gid":0}});
    let p = process.unwrap_or(&empty_process);
    object(
        p,
        "process",
        &[
            "commandLine",
            "apparmorProfile",
            "scheduler",
            "selinuxLabel",
            "ioPriority",
            "execCPUAffinity",
        ],
    )?;
    if p.get("oomScoreAdj")
        .is_some_and(|score| score.as_i64() != Some(0))
    {
        return Err(invalid("unsupported process.oomScoreAdj"));
    }
    let terminal = boolean(&p["terminal"], false)?;
    let console_size = terminal
        .then(|| console_size(&p["consoleSize"]))
        .transpose()?;
    let u = &p["user"];
    object(u, "process.user", &["username"])?;
    let uid = credential_id(&u["uid"])?;
    let gid = credential_id(&u["gid"])?;
    let umask = process_umask(u.get("umask"))?;

    let capability_spec = &p["capabilities"];
    if !capability_spec.is_null() {
        object(capability_spec, "capabilities", &[])?;
    }
    let caps = CapabilitySets {
        bounding: capmask(&capability_spec["bounding"])?,
        effective: capmask(&capability_spec["effective"])?,
        permitted: capmask(&capability_spec["permitted"])?,
        inheritable: capmask(&capability_spec["inheritable"])?,
        ambient: capmask(&capability_spec["ambient"])?,
    };

    let args = strings(&p["args"])?;
    if process.is_some() && args.first().is_none_or(String::is_empty) {
        return Err(invalid("process.args needs a program"));
    }
    let no_new_privs = boolean(&p["noNewPrivileges"], false)?;
    caps.validate(uid, no_new_privs)?;
    let env = strings(&p["env"])?;
    if env
        .iter()
        .any(|item| item.split_once('=').is_none_or(|(key, _)| key.is_empty()))
    {
        return Err(invalid("expected NAME=VALUE in process.env"));
    }

    let mut limits = Vec::new();
    for entry in array(&p["rlimits"])? {
        let limit = rlimit(entry)?;
        if limits.iter().any(|&(id, _, _)| id == limit.0) {
            return Err(invalid("duplicate resource limit"));
        }
        limits.push(limit);
    }

    Ok(Spec {
        namespace_flags: bundle.namespace_flags,
        wait_for_create_hooks: false,
        cwd: absolute(&p["cwd"])?.to_owned(),
        uid,
        gid,
        umask,
        caps,
        args,
        groups: array(&u["additionalGids"])?
            .iter()
            .map(credential_id)
            .collect::<io::Result<_>>()?,
        env,
        terminal,
        console_size,
        readonly: bundle.readonly,
        no_new_privs,
        mounts: bundle.mounts,
        sysctl: bundle.sysctl,
        masked_paths: bundle.masked_paths,
        readonly_paths: bundle.readonly_paths,
        limits,
        hooks: bundle.hooks,
        state: Value::Null,
        hostname: bundle.hostname,
    })
}

/// Returns the requested namespace clone flags after checking Linux isolation and resource settings.
fn validate_linux(linux: &Value) -> io::Result<u32> {
    if linux.is_null() {
        return Ok(0);
    }
    object(
        linux,
        "linux",
        &[
            "netDevices",
            "mountLabel",
            "intelRdt",
            "memoryPolicy",
            "personality",
            "timeOffsets",
        ],
    )?;
    if let Some(value) = linux.get("cgroupsPath") {
        let path = text(value)?;
        if !path.is_empty()
            && (!path.starts_with('/')
                || path[1..]
                    .split('/')
                    .any(|name| matches!(name, "" | "." | "..")))
        {
            return Err(invalid(
                "linux.cgroupsPath must name an absolute, non-root cgroupfs path",
            ));
        }
    }
    for field in ["devices", "uidMappings", "gidMappings"] {
        if !array(&linux[field])?.is_empty() {
            return Err(invalid(format!("unsupported linux.{field}")));
        }
    }
    if !linux["rootfsPropagation"].is_null()
        && !matches!(
            text(&linux["rootfsPropagation"])?,
            "private" | "rprivate" | ""
        )
    {
        return Err(invalid(
            "shared rootfs propagation requires a host filesystem backend",
        ));
    }
    validate_resources(&linux["resources"])?;
    namespace_flags(&linux["namespaces"])
}

/// Converts guest namespace requests to clone flags, temporarily ignoring new network and PID namespaces.
fn namespace_flags(namespaces: &Value) -> io::Result<u32> {
    let mut flags = 0;
    let mut seen = BTreeSet::new();
    for ns in array(namespaces)? {
        object(ns, "namespace", &[])?;
        let ty = text(&ns["type"])?;
        if !seen.insert(ty)
            || ns
                .get("path")
                .map(text)
                .transpose()?
                .is_some_and(|path| !path.is_empty())
        {
            return Err(invalid(format!("unsupported namespace {ns}")));
        }
        if ty == "network" {
            // TODO: Create the sandbox's host network namespace before launching
            // the proxy's workers and helper. Acceptance currently adds no host
            // isolation. Never forward this request as a guest CLONE_NEWNET.
            continue;
        }
        if let Some((_, flag, _)) = NAMESPACE_TYPES.iter().find(|(name, _, _)| *name == ty) {
            flags |= *flag as u32;
            continue;
        }
        if ty == "pid" {
            // TODO: Create a child guest PID namespace once Asterinas supports
            // it. Until then the workload shares the agent's PID space and is
            // not PID 1. Moving the host proxy cannot supply guest PID semantics.
            continue;
        }
        return Err(invalid(format!("unsupported namespace type {ty}")));
    }
    Ok(flags)
}

/// Rejects unsupported resource limits and validates device rules without applying them.
fn validate_resources(resources: &Value) -> io::Result<()> {
    if resources.is_null() {
        return Ok(());
    }
    object(resources, "linux.resources", &[])?;
    for field in [
        "memory",
        "cpu",
        "pids",
        "blockIO",
        "hugepageLimits",
        "network",
        "rdma",
        "unified",
        "devices",
    ] {
        if field == "devices" {
            validate_device_rules(&resources[field])?;
            continue;
        }
        if let Some(value) = resources.get(field)
            && !(value.is_null()
                || value.as_object().is_some_and(|o| o.is_empty())
                || value.as_array().is_some_and(|a| a.is_empty()))
        {
            return Err(invalid(format!(
                "unsupported linux.resources.{field}: {value}"
            )));
        }
    }
    Ok(())
}

/// Checks host device rules until the placement backend can enforce them.
fn validate_device_rules(rules: &Value) -> io::Result<()> {
    for rule in array(rules)? {
        object(rule, "linux.resources.devices entry", &[])?;
        if !rule["allow"].is_boolean() {
            return Err(invalid("linux.resources.devices.allow must be a boolean"));
        }
        if !rule["type"].is_null() && !matches!(text(&rule["type"])?, "a" | "b" | "c") {
            return Err(invalid("invalid linux.resources.devices.type"));
        }
        for field in ["major", "minor"] {
            if !rule[field].is_null() && !rule[field].as_i64().is_some_and(|n| n >= -1) {
                return Err(invalid(format!("invalid linux.resources.devices.{field}")));
            }
        }
        if !rule["access"].is_null() && !text(&rule["access"])?.bytes().all(|c| b"rwm".contains(&c))
        {
            return Err(invalid("invalid linux.resources.devices.access"));
        }
    }
    // TODO: Apply these rules to the host sandbox's device policy, adding the
    // access needed by the endovisor. For now they are accepted but not enforced.
    // Keep host device numbers out of Spec; Asterinas uses its own device policy.
    Ok(())
}

/// Copies a `startContainer` hook into the specification consumed by the guest agent.
fn start_hook(hook: &Value) -> io::Result<Hook> {
    object(hook, "hook", &[])?;
    Ok(Hook {
        path: absolute(&hook["path"])?.to_owned(),
        timeout_secs: number(&hook["timeout"], 0)? as u64,
        args: strings(&hook["args"])?,
        env: strings(&hook["env"])?,
    })
}

/// Resolves a supported resource name and returns its Linux ID, soft limit and hard limit.
fn rlimit(limit: &Value) -> io::Result<(u32, u64, u64)> {
    let soft = limit["soft"]
        .as_u64()
        .ok_or_else(|| invalid("invalid rlimit soft value"))?;
    let hard = limit["hard"]
        .as_u64()
        .ok_or_else(|| invalid("invalid rlimit hard value"))?;
    if soft > hard {
        return Err(invalid("rlimit soft exceeds hard"));
    }
    let resource = match text(&limit["type"])? {
        "RLIMIT_DATA" => libc::RLIMIT_DATA,
        "RLIMIT_NOFILE" => libc::RLIMIT_NOFILE,
        "RLIMIT_AS" => libc::RLIMIT_AS,
        "RLIMIT_NICE" => libc::RLIMIT_NICE,
        // Podman can explicitly request unlimited NPROC. The guest can report
        // that setting, but it cannot enforce a finite per-user process limit.
        "RLIMIT_NPROC" if soft == libc::RLIM_INFINITY && hard == libc::RLIM_INFINITY => {
            libc::RLIMIT_NPROC
        }
        other => return Err(invalid(format!("unsupported rlimit {other}"))),
    };
    Ok((resource, soft, hard))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Constructs a minimal OCI configuration for parser tests.
    fn base() -> Value {
        json!({
            "ociVersion":"1.1.0",
            "root":{"path":"rootfs"},
            "process":{"args":["/bin/sh"],"cwd":"/","user":{"uid":0,"gid":0}}
        })
    }

    /// Explicit placements use canonical absolute cgroupfs paths.
    #[test]
    fn cgroup_path_forms() {
        let mut config = base();
        for path in ["", "/docker/demo"] {
            config["linux"] = json!({"cgroupsPath": path});
            assert!(parse(&config).is_ok(), "{path}");
        }
        for path in [
            "/",
            "relative",
            "system.slice:runkl:demo",
            "/a/../b",
            "/a/./b",
            "//b",
        ] {
            config["linux"] = json!({"cgroupsPath": path});
            assert!(parse(&config).is_err(), "{path}");
        }
    }

    /// A new network namespace currently supplies no guest clone flag.
    #[test]
    fn new_network_namespace() {
        let mut config = base();
        for request in [
            json!({"type":"network"}),
            json!({"type":"network","path":""}),
        ] {
            config["linux"] = json!({"namespaces":[request]});
            assert_eq!(parse(&config).unwrap().namespace_flags, 0);
        }
    }

    /// A list of distinct namespace requests has the union of the individual flags.
    /// Namespace joins and duplicate types are rejected before backend selection.
    #[test]
    fn namespace_combinations() {
        let flags = |requests: Value| {
            let mut config = base();
            config["linux"] = json!({"namespaces": requests});
            parse(&config).ok().map(|spec| spec.namespace_flags)
        };
        for (left, right) in [
            ("network", "pid"),
            ("network", "uts"),
            ("pid", "uts"),
            ("network", "user"),
        ] {
            let one = flags(json!([{"type":left}]));
            let two = flags(json!([{"type":right}]));
            assert_eq!(
                flags(json!([{"type":left},{"type":right}])),
                one.zip(two).map(|(a, b)| a | b)
            );
        }
        for kind in ["network", "pid", "uts"] {
            for path in [
                json!(format!("/proc/self/ns/{kind}")),
                json!(42),
                Value::Null,
            ] {
                assert_eq!(flags(json!([{"type":kind, "path": path}])), None);
            }
            assert_eq!(flags(json!([{"type":kind},{"type":kind}])), None);
        }
    }

    /// Device filters are accepted but never copied into the guest configuration.
    #[test]
    fn device_rules_are_accepted_without_guest_filters() {
        let mut config = base();
        let original = serde_json::to_value(parse(&config).unwrap()).unwrap();
        config["linux"] = json!({"resources":{"devices":[
            {"allow":false,"access":"rwm"},
            {"allow":true,"type":"c","major":1,"minor":3,"access":"rwm"},
            {"allow":false,"type":"b","major":-1,"minor":-1,"access":"w"}
        ]}});
        assert_eq!(
            serde_json::to_value(parse(&config).unwrap()).unwrap(),
            original
        );
        for rule in [
            json!(false),
            json!({"allow":"false"}),
            json!({"allow":true,"type":"char"}),
            json!({"allow":true,"major":-2}),
            json!({"allow":true,"minor":"3"}),
            json!({"allow":true,"access":"rwx"}),
        ] {
            config["linux"]["resources"]["devices"] = json!([rule]);
            assert!(parse(&config).is_err(), "{rule}");
        }
    }

    /// Checks create-time handling of an omitted process, extension keys and an empty command.
    #[test]
    fn optional_process_and_extension_properties() {
        let mut config = base();
        config.as_object_mut().unwrap().remove("process");
        config["org.example.extension"] = json!("ignored");
        assert!(parse(&config).is_ok());
        config["process"] = json!({"args":[],"cwd":"/","user":{"uid":0,"gid":0}});
        assert!(parse(&config).is_err());
    }

    /// Checks devpts mode ranges while leaving tmpfs data interpretation to the guest kernel.
    #[test]
    fn filesystem_specific_mount_modes() {
        let mut mount = json!({"destination":"/dev/pts", "type":"devpts"});
        for option in ["mode", "ptmxmode"] {
            let valid = format!("{option}=0777");
            mount["options"] = json!([valid]);
            assert_eq!(fs_mount(&mount).unwrap().data, valid);
            mount["options"] = json!([format!("{option}=1000")]);
            assert!(fs_mount(&mount).is_err());
        }
        mount["type"] = json!("tmpfs");
        mount["options"] = json!(["mode=7777"]);
        assert_eq!(fs_mount(&mount).unwrap().data, "mode=7777");
        mount["options"] = json!(["nosuid", "mode=1777", "uid=123", "gid=456", "size=65536k"]);
        let parsed = fs_mount(&mount).unwrap();
        assert_eq!(parsed.data, "mode=1777,uid=123,gid=456,size=65536k");
        assert_eq!(parsed.flags, libc::MS_NOSUID);
        // Kernel-specific options and invalid values reach the filesystem too.
        mount["options"] = json!(["nr_inodes=1024", "mode=10000"]);
        assert_eq!(fs_mount(&mount).unwrap().data, "nr_inodes=1024,mode=10000");
        for bad in ["", "mode=0600,uid=12"] {
            mount["options"] = json!([bad]);
            assert!(fs_mount(&mount).is_err());
        }
    }

    /// Limits block image imports to the three manager configuration destinations.
    #[test]
    fn imported_configuration_mounts() {
        let mut mount =
            json!({"type":"bind", "source":"/host/config", "options":["rbind", "rprivate", "ro"]});
        for path in ["/etc/resolv.conf", "/etc/hostname", "/etc/hosts"] {
            mount["destination"] = json!(path);
            let imported = fs_mount(&mount).unwrap();
            assert_eq!(imported.source, "/host/config");
            assert_eq!(imported.flags, libc::MS_RDONLY);
        }
        for path in ["/data", "/etc", "/etc/../etc/hosts"] {
            mount["destination"] = json!(path);
            assert!(fs_mount(&mount).is_err());
        }
        mount["destination"] = json!("/etc/hosts");
        mount["source"] = json!("relative");
        assert!(fs_mount(&mount).is_err());
        mount["source"] = json!("/host/config");
        mount["options"] = json!(["ro", "rw", "nosuid", "noexec", "nodev"]);
        assert_eq!(
            fs_mount(&mount).unwrap().flags,
            libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV
        );
        mount["options"] = json!(["rshared"]);
        assert!(fs_mount(&mount).is_err());
    }

    /// Accepts skipped mqueue requests without bypassing ordinary mount validation.
    #[test]
    fn deferred_mqueue_mount() {
        let mut mount = json!({
            "type": "mqueue", "source": "mqueue", "destination": "/dev/mqueue",
            "options": ["nosuid", "noexec", "nodev"]
        });
        let parsed = fs_mount(&mount).unwrap();
        assert_eq!(parsed.ty, "mqueue");
        assert_eq!(parsed.dest, "/dev/mqueue");
        assert_eq!(
            parsed.flags,
            libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV
        );
        mount["destination"] = json!("relative");
        assert!(fs_mount(&mount).is_err());
        mount["destination"] = json!("/dev/mqueue");
        mount["options"] = json!(["unknown"]);
        assert!(fs_mount(&mount).is_err());
    }

    /// Preserves generic cgroup requests for guest selection without accepting v1 controllers.
    #[test]
    fn cgroup_mounts() {
        for kind in ["cgroup", "cgroup2"] {
            let mut mount = json!({
                "type": kind, "source": "cgroup", "destination": "/sys/fs/cgroup",
                "options": ["ro", "nosuid", "noexec", "nodev"]
            });
            let parsed = fs_mount(&mount).unwrap();
            assert_eq!(parsed.ty, kind);
            assert_eq!(parsed.source, "cgroup");
            assert_eq!(parsed.dest, "/sys/fs/cgroup");
            assert_eq!(
                parsed.flags,
                libc::MS_RDONLY | libc::MS_NOSUID | libc::MS_NOEXEC | libc::MS_NODEV
            );
            assert!(parsed.data.is_empty());
            for option in ["cpu", "memory", "name=systemd"] {
                mount["options"] = json!([option]);
                assert!(fs_mount(&mount).is_err());
            }
        }
    }

    /// Checks the advertised minor-version range while allowing patch updates within that range.
    #[test]
    fn supported_oci_versions() {
        let mut config = base();
        for version in [OCI_VERSION_MIN, OCI_VERSION_MAX, "1.3.99"] {
            config["ociVersion"] = json!(version);
            assert!(parse(&config).is_ok());
        }
        config["ociVersion"] = json!("1.4.0");
        let error = parse(&config).err().unwrap().to_string();
        assert!(error.contains("1.4.0") && error.contains("1.0 through 1.3"));
    }

    /// A new PID namespace currently supplies no guest clone flag.
    #[test]
    fn new_pid_namespace() {
        let mut config = base();
        for request in [json!({"type":"pid"}), json!({"type":"pid","path":""})] {
            config["linux"] = json!({"namespaces":[request]});
            assert_eq!(parse(&config).unwrap().namespace_flags, 0);
        }
    }

    /// Only a terminal interprets OCI dimensions and inherits default rows and columns.
    #[test]
    fn terminal_dimensions() {
        let mut config = base();
        config["process"]["consoleSize"] = json!({"width":65536});
        assert_eq!(parse(&config).unwrap().console_size, None);
        config["process"]["terminal"] = json!(false);
        assert_eq!(parse(&config).unwrap().console_size, None);
        config["process"]["terminal"] = json!(true);
        assert!(parse(&config).is_err());
        config["process"]["consoleSize"] = json!({"width":0,"height":null});
        assert_eq!(parse(&config).unwrap().console_size, Some([24, 0]));
        config["process"]["consoleSize"] = json!({"height":42});
        assert_eq!(parse(&config).unwrap().console_size, Some([42, 80]));
    }

    /// An explicit zero clears the workload umask, while a malformed value fails validation.
    #[test]
    fn explicit_umask() {
        let mut config = base();
        config["process"]["user"]["umask"] = json!(0);
        assert_eq!(parse(&config).unwrap().umask, 0);
        for invalid in [Value::Null, json!(-1), json!(0o1000)] {
            config["process"]["user"]["umask"] = invalid;
            assert!(parse(&config).is_err());
        }
    }

    /// A configured limit must be enforceable by the guest during the limited operation.
    #[test]
    fn unenforced_resource_limits() {
        let mut config = base();
        for resource in ["RLIMIT_NPROC", "RLIMIT_SIGPENDING", "RLIMIT_FSIZE"] {
            config["process"]["rlimits"] = json!([{"type":resource,"soft":1,"hard":2}]);
            assert!(parse(&config).is_err(), "{resource}");
        }
        config["process"]["rlimits"] =
            json!([{"type":"RLIMIT_NPROC","soft":1,"hard":libc::RLIM_INFINITY}]);
        assert!(parse(&config).is_err());
        config["process"]["rlimits"] =
            json!([{"type":"RLIMIT_NPROC","soft":libc::RLIM_INFINITY,"hard":libc::RLIM_INFINITY}]);
        assert_eq!(
            parse(&config).unwrap().limits,
            vec![(libc::RLIMIT_NPROC, u64::MAX, u64::MAX)]
        );
        config["process"]["rlimits"] = json!([{"type":"RLIMIT_NOFILE","soft":1,"hard":2}]);
        assert_eq!(
            parse(&config).unwrap().limits,
            vec![(libc::RLIMIT_NOFILE, 1, 2)]
        );
    }

    /// Guest ptrace authority is allowed within the sandbox's isolation boundary.
    #[test]
    fn guest_ptrace_capability() {
        let mut config = base();
        config["process"]["capabilities"] = json!({
            "bounding": ["CAP_SYS_PTRACE"],
            "effective": ["CAP_SYS_PTRACE"],
            "permitted": ["CAP_SYS_PTRACE"]
        });
        assert_eq!(parse(&config).unwrap().caps.effective, 1 << 19);
    }

    /// Nonroot exec cannot acquire an ambient capability outside the configured effective set.
    #[test]
    fn nonroot_ambient_capability() {
        let mut config = base();
        config["process"]["user"]["uid"] = json!(1000);
        config["process"]["capabilities"] = json!({
            "ambient":["CAP_CHOWN"], "permitted":["CAP_CHOWN"], "inheritable":["CAP_CHOWN"]
        });
        assert!(parse(&config).is_err());
        config["process"]["capabilities"]["effective"] = json!(["CAP_CHOWN"]);
        assert!(parse(&config).is_ok());
    }

    /// Checks rejection of unsupported mounts and CPU quotas.
    #[test]
    fn live_mounts_and_unenforceable_access_controls_fail() {
        let mut config = base();
        config["mounts"] =
            json!([{"destination":"/data","source":"/host","type":"bind","options":["ro"]}]);
        assert!(parse(&config).is_err());
        config["mounts"][0]["type"] = json!("tmpfs");
        config["mounts"][0]["options"] = json!(["rbind"]);
        assert!(parse(&config).is_err());
        config["mounts"] = json!([]);
        config["linux"] = json!({"resources":{"cpu":{}}});
        assert!(parse(&config).is_ok());
        config["linux"]["resources"]["cpu"] = json!({"quota":2000});
        assert!(parse(&config).is_err());
    }
}
