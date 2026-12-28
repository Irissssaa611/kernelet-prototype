# TypedIO Block workload root

`mod.rs` prepares the boot inputs and releases task-local files.
`imports.rs` validates and stages the three supported configuration files.
`source.rs` checks source inodes and watches them across host hooks.
`stage.rs` walks the pinned source, builds a private tree and computes the digest for hook verification.
`format.rs` runs `mke2fs` separately for the initial root and the per-task imports.
`snapshot.rs` locks and publishes managed disks using the directory templates in `owners.json`.
The PID 1 archive is built separately in `../bootstrap.rs`.

The root import preserves files underneath configuration mounts.
On the next attachment, PID 1 restores displaced symlinks and removes temporary mountpoints before applying new imports.
It identifies the temporary files by their hardlinks outside the workload root.
On a writable root, PID 1 bind-mounts `/etc` onto itself while temporary entries are present so the workload cannot rename their parent.

## Writable layer ownership

The manager owns `runkl-root.ext2` in a root-controlled container directory.
The CLI pins that directory without traversing symlinks.
It locks a new unnamed file or the existing image exclusively and passes the same open file description through the proxy and bridge to the endovisor.
The proxy links a new disk only when it handles `CommitCreate`, after saving the created state and any requested PID file.
If the creator disconnects before that request, closing the anonymous file discards the import.
Busy disks and detected mount failures abort creation.
The runtime never reformats an existing image.

| Owner | Location and lifetime |
| --- | --- |
| Docker in the supplied VM | The `/etc/hosts` source identifies `/var/lib/docker/containers/<id>`. Docker removes the directory with the container. |
| Rootful Podman with the supplied profile | Podman owns `/var/lib/containers/storage/overlay-containers/<id>/userdata` and removes it with the container. |
| Explicit manager, including the containerd workflow | Set `org.asterinas.runkl.snapshot` to `managed`. The manager must provision `/var/lib/runkl-workloads/<id>` for one container and remove it after its final task. Assign distinct IDs across namespaces using this store. |
| Standalone OCI task without a manager store | The runtime keeps `root.ext2` in task state until `runkl delete`. Reusing an OCI ID alone provides no storage identity. |
