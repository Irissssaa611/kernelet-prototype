# Filesystem backends and host mounts in runkl

The user chooses **virtio-fs or virtio-blk** as the sandbox’s filesystem backend. Both are long-term supported design targets. A virtio-blk sandbox must be usable without virtio-fs, and the runtime must not silently change the selected mode. The choice covers the root filesystem and additional mounts, including Docker’s `/etc/resolv.conf`, `/etc/hostname` and `/etc/hosts`.

The modes provide different host access semantics. Virtio-fs shares selected host filesystem objects. Virtio-blk exposes block storage; ordinary host files require a separate copy into the guest. Supporting both modes therefore does not mean promising live host-directory sharing in both.

`runkl` has a VM-like isolation boundary with one Asterinas kernel and one OCI container per sandbox. Linux and Asterinas have separate VFS and mount namespaces. The host runtime prepares sources; the endovisor’s backends transport filesystem or block operations; Asterinas drivers expose them in the guest; and the agent constructs the workload’s root and mounts. The PID proxy is not the filesystem data path.

## User selection and common mount preparation

The runtime must expose a user-selectable backend setting and preserve the resolved choice in the instance configuration.
The choice is fixed at `create`.
A missing selected backend fails creation rather than switching to another mode.
See [current implementation](#current-implementation) for the available settings.

For either mode, the host resolves OCI sources in the caller’s host mount environment and pins the selected objects before preparing exports, devices or copies. It records ownership against the sandbox instance rather than the reusable container ID. The agent receives stable source identities, destinations and mount options, then applies mounts in OCI order. It preserves file-versus-directory type and the requested access restrictions; a read-only root may contain an independently writable volume. Required preparation failures abort `create` before the workload executes. [OCI mounts](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config.md#mounts)

The agent passes filesystem-specific options, such as tmpfs `mode`, `uid`, `gid` and `size`, to the guest mount syscall. Asterinas owns their interpretation; the agent does not compensate for missing semantics with later `chmod` or `chown` calls. To populate a read-only `/dev`, it mounts writable during device setup and then applies the requested read-only flag. **TODO — implementation:** see [tmpfs mount options](limitation.md#tmpfs-mount-options).

For example, this bundle requests a Docker-generated file and a user directory:

```json
{
  "mounts": [
    {
      "type": "bind",
      "source": "/var/lib/docker/containers/demo/resolv.conf",
      "destination": "/etc/resolv.conf",
      "options": ["rbind", "rprivate"]
    },
    {
      "type": "bind",
      "source": "/srv/demo/data",
      "destination": "/data",
      "options": ["rbind", "rprivate", "rw"]
    }
  ]
}
```

Virtio-fs can expose these host objects directly. Virtio-blk cannot interpret either pathname as a block device. Its handling of ordinary files and directories is defined separately below, including the limits of a copy policy.

## Virtio-fs: share filesystem objects

### Root filesystem and host binds

The host runtime exports the manager-prepared root filesystem and each selected bind source through a sandbox-specific filesystem-sharing backend. The guest driver mounts the exports, and the agent uses the root export as the workload root and binds the additional sources at their destinations. The agent’s staging paths remain outside the workload’s exposed root.

```text
host root directory / selected bind source
    -> scoped virtio-fs export
    -> Asterinas virtio-fs mount
    -> workload root / guest bind mount
```

An export of Docker’s resolver file exposes that file, not neighboring container files. A directory export exposes the selected subtree, subject to the agreed submount policy. Guest reads and writes are serviced against the exported host objects. Writes to `/data/result` change `/srv/demo/data/result`, and caller-owned data survives sandbox deletion. `fsync` reaches the host filesystem’s synchronization operation and reports its result.

The backend must retain object identity. Replacing a host pathname after a single file has been bound must not silently retarget that bind. Replacing an entry beneath an exported directory must instead be visible as a directory-entry change. Host and guest changes must become visible under the backend’s documented consistency rules.

### Permissions and consistency

Asterinas enforces workload credentials and guest mount restrictions. The host backend also enforces export scope and access; guest root must not imply unrestricted host access. A read-only export rejects host-bound writes even if guest code bypasses its workload mount. Separate read-only and writable exports of the same object retain their respective rights.

**TODO:** define credential mapping, cache invalidation, concurrent access, `mmap`, locks, extended attributes and filesystem notifications in the backend contract. Sharing file contents does not automatically provide cross-boundary `inotify` events. Unsupported operations must return errors rather than succeed against a private copy.

## Virtio-blk: mount block storage and import ordinary files

This mode does not start virtio-fs. It needs a host block backend, an Asterinas virtio-blk driver and a guest filesystem driver for the supplied image format. The agent can boot from a small runtime bootstrap containing its own code; the workload root then comes from block storage rather than being embedded in that bootstrap.

### Root filesystem

When the manager supplies a dedicated block-backed container filesystem, the runtime obtains its backing device, filesystem type and authorized root location through the manager/storage integration. The agent mounts the guest device and enters the prepared workload root. The runtime must not infer that an arbitrary host directory grants access to its entire underlying disk.

When the manager supplies only a directory tree, the mode needs an image-preparation path: build a private filesystem image containing that tree, then attach the image through virtio-blk. This is a copy at preparation time. Guest writes affect the image, not the original host directory. **TODO:** define the image format, metadata preservation, writable-layer ownership and manager lifecycle integration. A manager must know whether its writable layer is the supplied block volume or a runtime-created image; the runtime must not claim that copying preserves the manager’s host directory updates.

```text
manager-provided block filesystem ----+
                                     |
host root tree -> private FS image ---+-> virtio-blk
                                          -> guest filesystem mount
                                          -> workload root
```

A root image is not interchangeable with a live export. This distinction applies even when both contain identical files at startup.

### Persistent volumes

A dedicated, authorized block volume or filesystem image can back a guest mount directly. Writes persist in that backing storage, and `fsync` must propagate through the block flush/durability contract. Deleting the sandbox detaches a caller-owned volume without deleting or reformatting it. An image file may itself be stored in a host filesystem; host access to that image’s bytes does not create a live directory view of its contents.

The runtime and storage provider must coordinate exclusive filesystem ownership while the guest uses a writable volume. An ordinary filesystem must not be mounted independently for writing by both Linux and Asterinas. The same restriction applies to multiple guest writers unless the filesystem and storage design explicitly support them. Storage-provider ownership, image authorization and device identity must be established before attachment; an OCI pathname alone is insufficient authorization to expose a larger device.

### Docker files and directory binds

For ordinary host sources, the blk mode needs an import path independent of virtio-fs. Following Kata’s no-sharing approach, the host can transfer selected files to the agent, which stores them in a private guest staging area and bind-mounts the copies at the OCI destinations. This handles Docker’s resolver, hostname and hosts files without rebuilding the root image for every such file. A boot-time auxiliary image is another possible transfer mechanism; the **proposed baseline** is an agent file-copy operation, whose concrete protocol remains TODO.

Copied sources preserve the selected contents and supported metadata at preparation time. The guest applies mount flags to the copies, so a read-only root can still have a writable copied resolver file. Subsequent host changes do not automatically appear in the copy, and guest changes do not return to the original host file. Writable copies belong to sandbox scratch storage unless a separate persistent image was explicitly selected. Dynamic refresh would require a separate synchronization protocol; it is not a property of virtio-blk.

**Open policy — ordinary directory volumes.** Copying `/srv/demo/data` into a guest image cannot satisfy the live bind contract: a guest write does not update that host directory. The proposed baseline rejects such a request unless the caller explicitly opts into snapshot semantics; an opted-in copy must clearly identify its retention and output behavior. A caller requiring persistence should provide a dedicated block volume/image, or choose virtio-fs when it requires a live host-directory view. The set of automatically imported manager files, the copy opt-in and its configuration remain to be decided. Selecting blk must not silently turn an arbitrary user data volume into disposable scratch data.

**TODO:** specify copy limits, supported source types, ownership and metadata, path resolution, staging storage and error reporting. Sockets, device nodes and unsupported metadata cannot be treated as ordinary byte copies. Failed transfer or guest binding fails creation; an incomplete copy is not exposed as a successful mount.

## Recursive mounts and propagation

<div class="background">

**Linux: bind mounts and propagation.** A bind mount provides another path to an existing file or directory. A recursive bind also includes eligible mounts beneath a source directory. Propagation settings govern later mount/unmount events, not the sharing of file writes. Thus `rprivate` does not make a virtio-fs export into a snapshot, and `rbind` cannot make a blk-mode copy live. [Linux mount operations](https://man7.org/linux/man-pages/man2/mount.2.html)

</div>

The private-mount baseline covers Docker’s regular-file `rbind,rprivate` entries. The agent establishes private guest mounts in either mode. For virtio-fs directory sources, recursive export must preserve eligible source submounts and their restrictions. For blk volumes, the agent can bind the guest-mounted filesystem, but independent host submounts are not encoded in the block device. A directory copy likewise needs an explicit traversal policy; neither flattening nested mounts nor omitting them can silently stand in for a live recursive bind.

**TODO:** define cross-boundary shared/slave mount propagation before accepting requests that require it. Until supported, reject those requests. Recursive read-only requests also require enforcement on every affected mount view, independently of backend choice.

## Endovisor interfaces and resource lifetime

The endovisor must support both selected paths. The filesystem backend receives scoped, pinned host sources and serves guest filesystem operations. The block backend receives authorized open devices/images with access flags and serves block I/O, including flush and error reporting. Each attachment needs a stable guest identity and sandbox ownership. The agent control protocol describes exports, devices and copied sources separately so it can perform the appropriate guest mount operations.

TypedIO can provide corresponding filesystem or block transports/backends; it does not remove this distinction.
Backend and driver implementations are outside this runkl design.
**TODO:** define the concrete sandbox-fd ioctls and guest discovery protocol with the endovisor and Asterinas designs.
`KLET_ATTACH_DEVICE` attaches TypedIO Block, RAM-disk, and Vsock devices.
The current block path uses this interface.
Filesystem sharing still needs a backend and guest driver.
[Endovisor UAPI](../design/the-endovisor-uapi.md#klet_attach_device)

References, backend services and owned images outlive the short-lived `create` CLI and belong to the managed sandbox’s resource lifetime. The PID proxy is not their sole owner. On failed creation or deletion, stop guest access, resolve outstanding I/O, then release attachments and runtime-owned staging resources. Preserve caller-owned files and volumes. Writes already made to shared files or persistent volumes are not rolled back. Record ownership so cleanup can be retried without reopening replacement sources or deleting another sandbox’s resources.

Backend loss must not trigger an automatic mode switch or fallback copy. Before startup it fails creation; after startup it reports I/O failure and loss of a required backend becomes a sandbox failure. **TODO:** define shutdown coordination and ambiguous operation outcomes; an interrupted write must not be blindly replayed.

## Kata comparison

The virtio-fs export and guest-bind path follows Kata 4.4.0. Kata also supports block-backed roots/volumes and copies host files when filesystem sharing is unavailable. Its Firecracker guide uses block-backed storage with containerd’s devmapper snapshotter. [Filesystem sharing and copying](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/fs_share_linux.go) · [Block storage design](https://github.com/kata-containers/kata-containers/blob/4.4.0/docs/design/architecture/storage.md) · [Firecracker storage setup](https://github.com/kata-containers/kata-containers/blob/4.4.0/docs/how-to/how-to-use-kata-containers-with-firecracker.md)

The differences are the endovisor/Asterinas integration and runkl’s explicit two-mode selection. Kata configurations can combine block devices with filesystem sharing; that does not make virtio-fs a dependency of runkl’s blk mode. The proposed conservative policy for copied user directories is not a claim that Kata rejects all such copies.

## Current implementation

The OCI annotation `org.asterinas.runkl.rootfs` defaults to `typedio-blk`.
Only the directory-to-image path is implemented.
Requests for `typedio-fs`, unknown values and live host binds fail at `create`.
The agent mounts the private ext2 root through [TypedIO Block](../typedio/block.md).
The three Docker files use the auxiliary image option described above.
See [root lifetime and limits](limitation.md#root-snapshots-and-live-sharing) and [configuration-file imports](limitation.md#docker-configuration-file-copies).

## Acceptance criteria

### Backend selection and common behavior

Verify that a user can choose either mode, that the selected mode persists for the instance, and that blk succeeds with virtio-fs unavailable. Missing prerequisites fail without fallback. Test OCI mount order, file/directory type, mount flags, read-only roots with writable mounts, and unsupported propagation. Exercise partial preparation, backend loss, CLI exit and repeatable cleanup.

### Virtio-fs

Verify live host/guest changes, synchronized writes, retained caller data, source identity after pathname replacement and directory-entry updates. Test scoped access and supported credentials, separate read-only/writable exports, and recursive sources with nested mounts.

### Virtio-blk

Boot from a manager-supplied block root and, once its preparation policy is defined, a generated root image. Attach a persistent volume, write and synchronize data, delete the sandbox and verify the stored data after exclusive ownership is returned. Check that the runtime rejects conflicting writable mounts and preserves caller-owned storage.

Import Docker configuration files without virtio-fs and verify their guest destinations, metadata and mount flags. Verify that host changes and guest writes do not synchronize across a copied source. Reject ordinary directory volumes unless the defined snapshot opt-in applies; test retention and output behavior when it does. A successful copy is not evidence of live-sharing compatibility.
