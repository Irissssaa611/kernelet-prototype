# runkl overview

`runkl` runs an OCI bundle inside an Asterinas kernelet. Its host CLI follows the runc conventions used by container managers.

- [Developer guide](developer-guide.md) shows how to build, run and inspect a workload using the Make interface.
- [runkl design](runkl-design.md) follows one container from creation to deletion and explains how the host PID proxy and guest agent handle signals, standard streams, and process exit.
- [Current runkl limitations](limitation.md) collects missing features, skipped requests, temporary compatibility measures and guest-kernel limitations.
- [OCI Linux settings in runkl](oci-linux-settings.md) explains how the host and guest handle OCI Linux settings and compares each decision with Kata.
- [Filesystem backends and host mounts](host-bind-mounts.md) covers user-selected virtio-fs and virtio-blk modes, their root and volume paths, imported Docker files, and the different sharing and persistence semantics.
- [Cgroup mounts in runkl](cgroup-mounts.md) explains how an OCI cgroup mount exposes the guest hierarchy, independently of host sandbox accounting and resource-limit configuration.
- [Network namespaces in runkl](network-namespaces.md) defines the host network environment shared by the PID proxy, helper and carriers, its relationship to guest networking, and the remaining design questions.
- [PID namespaces in runkl](pid-namespaces.md) defines the long-term guest process model: the workload becomes PID 1 in a child namespace while the agent supervises it from outside.
- [OCI compatibility in runkl](oci-compatibility.md) defines the target lifecycle, hook and workload-environment contracts, with explicit OCI deviations and focused Kata/runsc comparisons.
