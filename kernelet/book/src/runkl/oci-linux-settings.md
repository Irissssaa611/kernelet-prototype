# OCI Linux settings in runkl

`runkl` runs containers behind a VM-like isolation boundary that the endovisor provides without hardware virtualization. Each sandbox runs **one OCI container** with its own Asterinas kernel. The Linux host schedules the sandbox’s virtual CPUs, and Asterinas handles the workload’s system calls. This division of responsibility is why `runkl` generally follows Kata Containers in assigning sandbox accounting to the host and workload setup to the guest agent. Kata can also run several containers in one VM. The comparisons below use Kata 4.4.0. Each example shows the relevant fragment of an OCI `config.json`. [runkl architecture](runkl-design.md#architecture)

## linux.cgroupsPath

This field names the cgroup in which the manager expects to account for the container. With one container per sandbox, a manager can observe its carrier CPU time and guest memory grant in a single host cgroup v2 group. For example, this bundle selects `/sys/fs/cgroup/docker/demo` in the host helper’s visible hierarchy. While the guest runs a CPU-intensive program, the manager can read that group’s `cpu.stat`. [OCI cgroups path](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config-linux.md#cgroups-path)

```json
{ "linux": { "cgroupsPath": "/docker/demo" } }
```

This host placement is separate from an OCI `mounts[]` entry for `/sys/fs/cgroup`. The [cgroup mount decision](cgroup-mounts.md) follows Kata in exposing the guest's own cgroup filesystem there; it does not share this host directory with the workload.

During `create`, the host helper (the bridge) reuses the named group or creates missing directories. If the field is omitted, the bridge creates a private `runkl-<instance-key>` child under its inherited group. An explicit path must be absolute, name a non-root group, and contain ordinary components. The bridge resolves it beneath the cgroup mount using the caller’s credentials, without following symlinks or crossing mounts. If Linux denies creation or migration into the target, `create` fails.

The bridge enters the group **before** calling `KLET_CREATE`, so the endovisor records the group for guest memory accounting. Each carrier belongs to the same group when it executes its vCPU descriptor, so Linux charges CPU time there. After forking the carrier, the bridge can return to its previous group. The manager delegates the memory controller to its subtree. The bridge propagates it through intermediate directories owned by `runkl` and preserves controller settings on manager-owned directories. [Endovisor UAPI](../design/the-endovisor-uapi.md) · [Carrier accounting](../design/carriers.md)

**Ownership and cleanup.** The bridge records the target in instance state before modifying the hierarchy. Each directory it creates carries a trusted extended attribute identifying the instances using it. A lock on the endovisor device serializes updates across runtime state roots. Failed creation, deletion and forced deletion use the same cleanup procedure. The bridge releases its key from the leaf upwards and removes a runtime-created group after its last user releases it. It preserves pre-existing groups and replacement groups at the same path. If the bridge dies between creating and marking a directory, cleanup preserves the unmarked directory. Before removing its last-owned group, the bridge waits for `cgroup.events` to report `populated 0`. A sandbox exit report can precede Linux completing carrier exit and removing its cgroup membership. The bridge uses the cgroup notification rather than assuming that the guest exit or sandbox exit alone makes the group removable. If the group stays populated past the bounded wait, deletion fails and retains the ownership record so the caller can retry; it does not kill unrelated host tasks.

**Kata comparison.** Kata’s Rust runtime uses the same host path as `runkl` (`/docker/demo`). Its Go runtime selects `/docker/kata_demo` and puts overhead in a separate cgroup unless `sandbox_cgroup_only` is enabled. Kata also enforces configured resource controls in per-container guest cgroups. Guest placement and overhead accounting remain open in `runkl`. [Kata Go placement](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/pkg/resourcecontrol/cgroups.go#L35-L43) · [Kata host threads](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/sandbox.go#L2940-L2972) · [Kata Rust placement](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime-rs/crates/resource/src/cgroups/mod.rs#L65-L99) · [Kata guest cgroup](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/rustjail/src/container.rs#L1762-L1791) · [Guest process placement](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/rustjail/src/container.rs#L1641-L1655)

**Open decisions for runkl**

- **Guest hierarchy.** Define the groups for the workload and the agent, what the workload sees through `/proc/self/cgroup` and `/sys/fs/cgroup`, and who removes the guest group.
- **Additional path forms.** Define the base for relative paths and the delegated unit for systemd’s `slice:prefix:name` syntax. The CLI rejects these forms pending that decision.
- **Limits and overhead.** Decide how Linux and Asterinas enforce CPU quotas and memory limits, and where to charge the PID proxy and host I/O. The next section covers device access.

**Acceptance.** Check each carrier’s host group, its increasing CPU usage, and the guest memory charge with the memory controller enabled. Exercise failed creation and deletion from a different cgroup with both manager-owned and runtime-created targets. When the bundle omits the path, check that deletion reclaims the private child.

## linux.resources.devices

This field lists device access rules in the order they apply. A rule matches a device by type and major/minor number. The example denies access to all devices, then allows reading (`r`), writing (`w`) and creating a node (`m`) for character device `1:3`, conventionally `/dev/null`. Docker includes these rules even for a container that requests no additional devices. A bundle uses the separate `linux.devices` field to request device nodes. [OCI allowed device list](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config-linux.md#allowed-device-list)

```json
{
  "linux": {
    "resources": {
      "devices": [
        { "allow": false, "access": "rwm" },
        { "allow": true, "type": "c", "major": 1, "minor": 3, "access": "rwm" }
      ]
    }
  }
}
```

**Host policy.** The runtime applies the ordered OCI rules to the sandbox on Linux, adding the host device access required to run it, including the bridge's access to the endovisor. The policy operates within the permissions delegated by the manager. Failure to establish it makes `create` fail.

**TODO — implementation:** see [unenforced device rules](limitation.md#namespaces-resources-and-devices).

**Guest policy.** The host omits the OCI device rules from the specification it sends to the agent. Asterinas enforces its own workload device policy using guest device numbers, including for nodes supplied by the image or created with `mknod`. For example, the guest policy allows the workload to use its own `/dev/null`. A custom OCI deny rule for `c 1:3` therefore does not disable the guest’s `/dev/null`. Conversely, an OCI allow rule for a host device does not attach that device to the sandbox.

**Kata comparison.** Same host/guest policy split as Kata’s Go runtime. The required host devices also differ: `runkl` needs the endovisor; Kata with KVM needs `/dev/kvm`. [Kata host rules](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/sandbox.go#L864-L881) · [Hypervisor device access](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/pkg/resourcecontrol/cgroups.go#L190-L202) · [Guest specification](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/kata_agent.go#L1098-L1104)

## linux.sysctl

This field requests kernel parameter values for the container. In this example, the manager asks the guest to allow an unprivileged process to bind low ports such as port 80. [OCI sysctl](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config-linux.md#sysctl)

```json
{ "linux": { "sysctl": { "net.ipv4.ip_unprivileged_port_start": "0" } } }
```

The host passes the names and string values to the guest agent. After preparing the workload’s filesystems, the agent tries to write each value to its entry in guest procfs. For the example, it writes `0` to `/proc/sys/net/ipv4/ip_unprivileged_port_start`. The agent does this **before** applying masked and read-only paths, so the bundle can also make `/proc/sys` read-only for the workload. If any lookup, open or write fails, the agent skips that setting and continues. Earlier writes remain in effect. Even if every entry fails, `create` can succeed.

**Kata comparison.** Kata skips a missing procfs entry. Other open or write errors fail container setup. [Kata sysctl writer](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/rustjail/src/container.rs#L1816-L1838)

## linux.maskedPaths

This list hides the contents of named files and directories from the workload. The names can still appear in directory listings. Given the following configuration, reading an existing `/proc/kcore` returns EOF, and listing an existing `/run/secrets` shows an empty directory. [OCI masked paths](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config-linux.md#masked-paths)

```json
{ "linux": { "maskedPaths": ["/optional/absent", "/proc/kcore", "/run/secrets"] } }
```

The host requires absolute container paths and rejects parent-directory components. During `create`, the guest agent resolves each path from the workload’s root after mounting filesystems such as procfs. It bind-mounts the guest’s `/dev/null` over a file and mounts an empty read-only tmpfs over a directory. It skips a missing path, including one with a non-directory ancestor. Any other lookup error or required mount failure makes `create` report the path and clean up the sandbox. For both masked and read-only paths, the agent rejects procfs symlinks such as `/proc/self` because they can resolve differently for the agent and workload.

**Kata comparison.** A filename containing `..`, such as `/data/a..b`, passes validation in `runkl` and fails in Kata. Kata reuses one tmpfs for all masked directories, while `runkl` permits separate mounts. [Kata mask handling](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/rustjail/src/mount.rs#L1129-L1183) · [Kata path check](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/rustjail/src/mount.rs#L1213-L1220)

**Acceptance.** Put the missing path first, then mask a file with known contents and a populated directory. Verify EOF, an empty directory and `EROFS` when creating an entry inside it. Verify that the source bundle retains both originals and that a required mount failure aborts `create` before workload execution.

## linux.readonlyPaths

This list preserves each path’s contents and prevents writes through its mount. With the following configuration, the workload can read guest kernel parameters under `/proc/sys` subject to normal file permissions. A write through that mount fails. [OCI read-only paths](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config-linux.md#readonly-paths)

```json
{ "linux": { "readonlyPaths": ["/proc/sys"] } }
```

The host requires absolute paths and rejects entries containing `..`. After applying masks, the guest agent processes read-only paths in list order. It recursively bind-mounts each path onto itself (`MS_BIND | MS_REC`) and remounts the named bind read-only (`MS_BIND | MS_REMOUNT | MS_RDONLY | MS_REC`). A separately mounted filesystem beneath the directory retains its own access mode unless the bundle also lists it. If both path policies name the same file, the workload sees the masked contents. An initial `ENOENT` skips the path. Other bind errors, including `ENOTDIR`, and all remount errors fail `create` with the affected path. The source bundle retains its file modes and data. [Linux bind-mount semantics](https://man7.org/linux/man-pages/man2/mount.2.html)

**Kata comparison.** On remount, `runkl` preserves existing restrictions such as `noexec`, `nodev` and `nosuid`. Kata omits those flags. [Kata remount and path validation](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/rustjail/src/mount.rs#L1186-L1220)

## linux.seccomp

A seccomp profile requests rules for the workload’s system calls. This example allows other calls and asks the kernel to return `EPERM` from `mkdir` and `mkdirat`. [OCI seccomp](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config-linux.md#seccomp)

```json
{
  "linux": {
    "seccomp": {
      "defaultAction": "SCMP_ACT_ALLOW",
      "syscalls": [
        { "names": ["mkdir", "mkdirat"], "action": "SCMP_ACT_ERRNO", "errnoRet": 1 }
      ]
    }
  }
}
```

For manager defaults and user profiles alike, `runkl create` warns that the workload will run without the requested filter, omits the profile from the guest configuration and continues bundle validation. The create phase of `runkl run` follows the same policy. The warning goes to stderr or to the log selected by `--log`, with level `warning` in JSON logs. `runkl features` reports `linux.seccomp.enabled` as `false`.

**Kata comparison.** Both skip the filter by default. Kata also offers an opt-in guest filter. [Kata configuration](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/config/configuration-qemu.toml.in#L608-L614) · [Kata profile handling](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime-rs/crates/runtimes/virt_container/src/container_manager/container.rs#L850-L854)

**Acceptance.** With the example profile and a writable directory, check that `create` emits the warning and that the workload can create a subdirectory there.
