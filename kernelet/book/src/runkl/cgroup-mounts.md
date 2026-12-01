# Cgroup mounts in runkl

`runkl` follows Kata's cgroup v2 mount behavior: an OCI mount with `type: "cgroup"` exposes the **guest's cgroup filesystem** at the requested container path. For Asterinas, the agent mounts `cgroup2`. The host's cgroup hierarchy remains separate. The host validator accepts both `cgroup` and `cgroup2`, and the agent uses Asterinas’s existing cgroup v2 filesystem. This mount support does not implement the guest resource management described under TODO below. The [compatibility chapter](oci-compatibility.md) defines the overall OCI compatibility target.

## What Docker asks the runtime to mount

The Docker configuration captured during integration testing includes this entry:

```json
{
  "mounts": [
    {
      "destination": "/sys/fs/cgroup",
      "type": "cgroup",
      "source": "cgroup",
      "options": ["ro", "nosuid", "noexec", "nodev"]
    }
  ]
}
```

Docker asks the runtime to make a cgroup filesystem visible at `/sys/fs/cgroup` inside the container. Here, `source: "cgroup"` is a pseudo-filesystem source label, not a host directory to copy or share. The options request a read-only mount with the usual restrictions on set-ID execution, executable files and device nodes.

<div class="background">

**Linux: cgroup filesystems.** A cgroup groups processes for resource accounting and control. The kernel exposes the hierarchy through a filesystem: directories represent groups, and files provide operations such as inspecting membership or configuring a supported resource controller. Cgroup v1 uses the filesystem type `cgroup`; cgroup v2 uses `cgroup2` and a unified hierarchy. These are different filesystem types at the `mount()` syscall boundary, not two names for the same filesystem. Mounting cgroupfs makes a hierarchy accessible; it does not, by itself, assign a process to a group or set a resource limit. [Linux cgroup v2 documentation](https://docs.kernel.org/admin-guide/cgroup-v2.html)

</div>

The OCI request and the eventual syscall therefore need not use the same type string. Kata treats the OCI `type: "cgroup"` entry specially. Its guest agent checks whether the guest uses cgroup v2 and, if so, mounts `cgroup2` at the requested destination. This is runtime interpretation of a container configuration, not a kernel alias or an emulation of missing kernel functionality. [Kata mount handling](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/rustjail/src/mount.rs)

## The host and guest have separate hierarchies

Suppose the same configuration also specifies:

```json
{ "linux": { "cgroupsPath": "/docker/demo" } }
```

On the **Linux host**, `runkl` uses this path to account for the sandbox's carriers and guest memory grant. The manager can read host counters under `/sys/fs/cgroup/docker/demo`. Linux sees the carrier processes that execute guest virtual CPUs; it does not see each Asterinas workload process as an independently schedulable Linux process. The [host placement decision](oci-linux-settings.md#linuxcgroupspath) defines this accounting and cleanup.

Inside **Asterinas**, the workload and agent are guest processes. A mount of guest cgroupfs exposes Asterinas's hierarchy, and its membership files refer to guest processes. It does not expose the host carrier group. Even when both kernels use the pathname `/sys/fs/cgroup`, they serve different kernel objects through different filesystems.

```text
Linux host                               Asterinas kernelet
/sys/fs/cgroup/docker/demo                workload's /sys/fs/cgroup
  accounts for carriers and                exposes guest cgroup hierarchy
  the sandbox's memory grant               containing guest processes

       host cgroup placement                 guest cgroupfs mount
       linux.cgroupsPath                     mounts[] entry
```

The host limit bounds the resources available to the sandbox as a whole. Guest controls can distribute or restrict resources among guest processes. They are separate controls: mounting guest cgroupfs neither imports the host's limits as guest controller settings nor grants the workload access to host cgroups. Each `runkl` sandbox has its own Asterinas kernel, so its guest hierarchy also belongs to that sandbox.

## How the agent handles the request

The host accepts the OCI cgroup mount request and passes it to the guest agent. While preparing the workload's filesystem, the agent selects Asterinas's cgroup v2 filesystem and mounts it at the destination resolved within the workload root. For the Docker example, the effective request is:

```c
// Illustrative guest syscall after resolving the workload's mount destination.
mount("cgroup", target, "cgroup2",
      MS_RDONLY | MS_NOSUID | MS_NOEXEC | MS_NODEV, "");
```

The agent preserves the OCI mount order, destination and requested access restrictions. An explicit `type: "cgroup2"` request uses the same guest filesystem. The runtime does not reinterpret v1-specific controller selections as equivalent v2 requests; those require separate support and must fail validation while unsupported.

The workload can read the membership and controller information that Asterinas provides. With the example's `ro` option, writes through that mount, including attempts to create a group or change membership, must fail. A read-only workload mount does not prevent the agent from managing the hierarchy through a separate writable mount when guest resource management is implemented.

If the required mount or access restrictions cannot be established, `create` fails and the runtime cleans up the partial sandbox. An empty directory, a tmpfs containing fabricated files, or an ignored mount error would not satisfy this request. Missing cgroup filesystem or controller semantics belong in Asterinas; `runkl` must not simulate them to make container creation appear successful.

**Kata comparison.** Same behavior as Kata 4.4.0's cgroup v2 mount path. Kata also supports a v1 path with separate controller mounts; this design targets Asterinas's v2 filesystem. [Kata `mount_cgroups` and `mount_cgroups_v2`](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/rustjail/src/mount.rs)

## What this decision leaves open

Mounting cgroupfs does not assign processes to groups, set resource limits or establish a cgroup namespace. Those policies and their open decisions belong to [linux.cgroupsPath](oci-linux-settings.md#linuxcgroupspath); this mount contract must not be interpreted as support for all of `linux.resources`.

## Acceptance

An integration test supplies the Docker mount entry above and checks that the workload sees a real `cgroup2` mount at `/sys/fs/cgroup`, with the requested restrictions. Membership must describe guest processes in the relevant guest group, and attempts to modify the hierarchy through the read-only mount must fail. The workload must not receive a bind mount of the host hierarchy. A required mount failure must fail `create` before workload execution and release the partial sandbox. Guest grouping and resource-limit enforcement need separate tests when those designs are implemented.
