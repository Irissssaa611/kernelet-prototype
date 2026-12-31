# Current runkl limitations

This page collects incomplete features, temporary compatibility behavior and known guest-kernel limitations. Accepting an OCI field does not necessarily mean enforcing its requested behavior. Each entry describes the current effect and links to the fuller design where one exists. Permanent compatibility policies are listed separately from work awaiting implementation.

## Filesystems and guest-kernel limitations

### POSIX message queues

**Temporary omission, pending Asterinas support.** `runkl` accepts a well-formed OCI mount with `type: "mqueue"`, logs a warning naming its destination, and skips the operation in the guest. For example, Docker's request to mount `mqueue` at `/dev/mqueue` does not prevent creation by itself. Ordinary mount syntax validation still applies.

The agent does not create a placeholder directory, cover existing files, or apply the skipped mount's flags. An existing destination keeps its prior contents and access mode; a missing destination stays absent unless another operation creates it. Later mounts still run in their configured order. The workload gains neither a message-queue filesystem nor POSIX `mq_*` operations. Asterinas lacks both the filesystem registration and the syscall handlers; this is not a kernelet feature restriction. **TODO:** replace this omission with a real guest mount once Asterinas implements the facility. Other filesystem errors are not ignored by this policy.

### Tmpfs mount options

**Asterinas limitation.** The runtime passes `mode`, `uid`, `gid` and `size` to the guest mount syscall, but current Asterinas ignores that filesystem data; permissions, ownership and capacity limits therefore do not match those requests. In particular, `/dev/shm` can remain mode 0755 instead of 1777, affecting non-root workloads. The runtime does not compensate with `chmod` or `chown`. [Filesystem setup](host-bind-mounts.md#user-selection-and-common-mount-preparation)

### Devpts mount options

**Asterinas limitation.** `runkl` accepts valid `newinstance`, `ptmxmode`, `mode` and `gid` options, but Asterinas ignores all four and creates a separate devpts instance on every mount.
A successful mount can leave permissions broader than requested. For example, even with `ptmxmode=0600`, `/dev/pts/ptmx` has mode `0666`, allowing other users to open it for reading and writing.

New PTY slave nodes have mode `0620` and GID `0`, even with `mode=0640,gid=5`.
For a workload terminal, `runkl` sets the slave's owner to the workload UID and leaves its mode and group unchanged.

### Cgroup directory visibility across mounts

**Asterinas defect.** After warming a directory lookup through one cgroupfs mount, removing the group through another mount can leave the first lookup returning the deleted directory. Cgroupfs accepts the stale cached directory during revalidation. The runtime does not work around this; its single-mount read-only behavior is separately verified. [Guest cgroup mounts](cgroup-mounts.md)

### Docker configuration-file copies

At `create`, the runtime imports regular files for `/etc/resolv.conf`, `/etc/hostname` and `/etc/hosts` into a separate, task-local disk.
Each source is limited to 1 MiB.
Source symlinks, unsupported attributes and duplicate destinations are rejected.
A mount covering the destination, such as `tmpfs` on `/etc`, also fails creation.
Skipped `mqueue` entries do not count as covering mounts.
The guest accepts a regular file, a symlink or a missing entry under a real `/etc` directory.
It creates the directory if absent and rejects a symlinked parent.
Creation warns about the copy policy.
Other bind destinations remain unsupported.

The copies do not synchronize in either direction, including changes made by subsequent host creation hooks.
The agent bind-mounts each copy with its own `ro` or `rw`, `nosuid`, `nodev` and `noexec` flags.
A read-only root can contain a writable copy.
The next task imports fresh files.
Omitting an import exposes the original entry again.

### Root snapshots and live sharing

[TypedIO Block](host-bind-mounts.md#current-implementation) imports a directory into a private ext2 image on first use.
Guest writes change that image and leave the caller’s tree unchanged.
The supplied manager profiles retain the disk across tasks of the same container and remove it with the container.
Standalone OCI tasks without a manager store lose the disk at `delete`.
Caller-supplied block volumes and live filesystem sharing remain unsupported.

**Mount and snapshot compatibility.** The runtime supports a subset of mount options; operations such as per-mount `rprivate` and `rbind` are not generally accepted.
The snapshot rejects extended attributes (including file capabilities), nested source mounts, immutable/append-only inode flags, and source mounts marked `nosuid`, `nodev` or `noexec`.
The importer rejects non-UTF-8 symlink targets and multiple names for the same symlink inode.
Imported timestamps have one-second resolution.
The 1 GiB data limit counts each distinct regular file rounded up to 4 KiB.
On the dedicated manager VM, `make install-profile` installs the runkl Podman profile and precreate hook to prepare compatible mounts.

## Namespaces, resources and devices

- **PID namespaces — temporarily accepted without isolation.** A new PID namespace request leaves the workload in the agent's guest PID namespace, with a PID greater than 1; its procfs can expose the outer guest process tree. The host proxy retains its host PID namespace. Guest PID namespace support and agent integration remain pending; replacement requires nested namespaces, namespace-aware process lookup and procfs, namespace-init behavior, namespace creation/handle operations, and agent integration for hooks, signal/wait handling and endpoint authorization. Temporary tests check acceptance and the existing guest PID space, not the target isolation. [PID namespace decision](pid-namespaces.md#temporary-implementation-and-target-design)
- **Network namespaces and external networking — incomplete.** A new network namespace request is accepted without creating or entering a host namespace. The proxy, helper and carriers retain their inherited host network environment; guest external connectivity requires a separate backend. The guest receives no network namespace flag either. A hook opening the proxy namespace can therefore affect the inherited host network environment. Replace this behavior with sandbox namespace creation, process placement and lifetime management; external connectivity also needs the host/guest data path. Temporary tests check acceptance without namespace changes. [Network namespace decision](network-namespaces.md#temporary-implementation-and-target-design)
- **Namespace joining and user mappings — unsupported.** Joining a namespace through a nonempty host path and user-namespace ID mappings are rejected; the sharing semantics need further design. [Namespace compatibility](oci-compatibility.md#configured-workload-environment)
- **Device rules — accepted without enforcement.** `linux.resources.devices` neither installs host filtering nor configures guest rules; existing host restrictions remain in force. Replace this omission with ordered host filtering, including required sandbox devices, and fail create if the required policy cannot be installed. Requests for additional device nodes through `linux.devices` are separately rejected. [Device policy](oci-linux-settings.md#linuxresourcesdevices)
- **Resource management — partial.** Host cgroup placement/accounting exists, but guest workload groups, OCI resource controls and overhead policy remain incomplete; unsupported controls such as CPU quotas are rejected. Relative and systemd-style cgroup paths are unsupported. A guest cgroupfs mount does not implement those controls. [Host placement and open decisions](oci-linux-settings.md#linuxcgroupspath) · [Guest resource management](cgroup-mounts.md#what-this-decision-leaves-open)

## Hooks, process management and transport

- **Invalid thread TLS — Asterinas limitation.** On x86-64, `clone(CLONE_SETTLS)` lacks the FS-base range validation needed to reject invalid arguments with `EPERM` at process creation. The endovisor checks the register values when installing them, which does not provide equivalent syscall error behavior.

- **Host hook effects — limited by the snapshot.** Host hooks cannot directly modify the guest filesystem through the proxy PID, and creation rejects edits to the imported source tree.
  The agent reports `MOUNTS_READY` before its root switch; the CLI runs creation hooks and rechecks the source tree before releasing it.
  Live filesystem sharing is required to preserve host edits through this path.
  `createContainer` is rejected unless `org.asterinas.runkl.host-create-container="true"` opts into host execution.
  The implementation does not yet enter the sandbox-specific host network namespace required by the target adaptation, and `features` omits this hook.
  Replace this opt-in path once host namespace placement is available; host execution will still be a deliberate difference from OCI, not guest execution.
  [Hook compatibility](oci-compatibility.md#lifecycle-hooks)
- **Additional processes — deferred.** Runc-compatible `exec` and independently observable process identities/exit results are not implemented. [CLI scope](runkl-design.md#command-line)
- **Native containerd shim — deferred.** The `io.containerd.runkl.v2` launcher uses the upstream runc shim; a dedicated Task API implementation is still an alternative design. [Manager integration](runkl-design.md#integration-and-code-organization)
- **Start acknowledgement.** If a fatal signal arrives after the child acknowledges release but before `execve` succeeds, the [start gate](runkl-design.md#runtime-operation-flow) closes just as it would on successful exec.
  The caller can see a successful start, `poststart` and a signal exit even if the application never ran.
- **Control and I/O transport.** The implementation uses [TypedIO Vsock](../typedio/vsock.md).
  The final [stream backend](runkl-design.md#standard-streams-and-terminals) remains open.
- **Failure recovery — incomplete exit evidence.** A sandbox exit record cannot reconstruct an application exit status lost with the control channel; recovering a lost reply requires further per-process state design. [Failure handling](runkl-design.md#control-transport-and-failure-handling)

## Deliberate compatibility policies

These differences are decisions, not promises of future implementation:

- **Seccomp:** manager defaults and user profiles are warned about and omitted; the guest workload runs without the requested filter. [linux.seccomp](oci-linux-settings.md#linuxseccomp)
- **Sysctls:** the agent tries each setting and skips every failed lookup, open or write, including unsupported Asterinas parameters. [linux.sysctl](oci-linux-settings.md#linuxsysctl)
- **Path restrictions:** masked/read-only paths through procfs symlinks such as `/proc/self` are rejected; read-only path handling does not automatically make separately mounted children read-only. [Path policies](oci-linux-settings.md#linuxreadonlypaths)
- **Deletion:** ordinary deletion also permits cleanup of a prepared container in `created`, differing from OCI's stopped-only requirement. [Lifecycle compatibility](oci-compatibility.md#lifecycle-and-process-identity)
