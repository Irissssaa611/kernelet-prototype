# runkl

The `runkl` workspace builds a Linux OCI runtime for Asterinas kernelets.
Podman or the containerd runc shim invokes the host CLI.
Every container gets one host PID proxy, one endovisor sandbox and a guest agent running as PID 1.
The proxy uses the same executable as the CLI.
[Installation and manager guide](../book/src/runkl/developer-guide.md) · [Runtime design](../book/src/runkl/runkl-design.md)

The [`tools/`](tools/README.md) directory contains the development Make command implementations for manager VMs, workload images and containers.

## Following a lifecycle request

1. On `create`, the host saves the bundle configuration and starts the PID proxy.
   The helper supplies a PID 1 bootstrap, attaches a private ext2 disk through TypedIO Block and assigns the sandbox a TypedIO Vsock CID.
   The agent prepares the child and reports readiness while the child waits for `start`.
   [Host lifecycle](host/src/lifecycle.rs) · [Sandbox helper](host/sandbox/src/main.rs) · [Guest supervision](agent/src/main.rs)
2. On `start`, the proxy sends a control frame and waits for the guest's reply.
   The control stream also carries signals, keepalives, terminal resizes and output acknowledgements.
   The data stream forwards workload bytes and reports EOF separately for each output.
   [PID proxy](host/src/proxy.rs) · [Wire protocol](protocol/src/lib.rs)
3. On workload exit, the agent reports its wait status and drains the output.
   The proxy records termination and supplies the host exit result to the manager.
   A later `delete` reopens the sandbox by its saved instance key and retires it after termination.
   [Instance records](host/src/state.rs) · [Sandbox cleanup](host/sandbox/src/main.rs)

Build searchable Rust documentation for the library, all three executables and their private modules from the repository root.

```sh
make -C kernelet/runkl docs
```

Open `kernelet/.build/runkl-rust/doc/runkl/index.html` for the host CLI.
The sibling directories `runkl_agent/`, `runkl_sandbox/` and `runkl_protocol/` contain the other crate indexes.

## Build

From the repository root, build the Asterinas guest image and the static x86-64 Linux release executables.
The install target copies all four artifacts into the selected root.

```sh
make -C kernelet image KLET_KERNEL=asterinas
make -C kernelet/runkl release
make -C kernelet/runkl install DESTDIR=/path/to/patched-host-root
```

The Linux host needs its matching endovisor module, a mounted procfs and a unified cgroup v2 hierarchy where the helper can join the selected carrier cgroup. An absolute OCI path selects that group; omitting it creates a private child of the inherited group. [Cgroup placement and ownership](../book/src/runkl/oci-linux-settings.md#linuxcgroupspath)
Sandbox management requires `CAP_SYS_ADMIN` in the initial user namespace.
Registering the guest image for the first time also requires `CAP_SYS_MODULE` there.

The host needs `/dev/klet-vsock` and `/usr/sbin/mke2fs` from e2fsprogs.
On first use the CLI imports the manager's unpacked root into a private ext2 image.
New tasks of a managed container reuse its writable layer.
The bootstrap contains the agent and configuration.
PID 1 mounts the disk and enters its workload subtree.
The default and only supported value of the OCI annotation `org.asterinas.runkl.rootfs` is `typedio-blk`.
Other values fail creation.

The importer accepts regular files for `/etc/resolv.conf`, `/etc/hostname` and `/etc/hosts` and applies separate guest bind mount flags.
Other host binds require filesystem sharing and fail creation.
The importer rejects visible extended attributes, restricted source mounts and nested mounts.
The 1 GiB data limit counts each distinct regular file rounded to 4 KiB.
Reserve space on the state filesystem for staging, the bootstrap and any configuration import disk.
The root disk uses the manager’s container storage for managed containers and the state filesystem for standalone tasks.
Guest writes reach the private image.
They never update the manager's directory.
Task deletion releases the attachment.
The manager removes the disk with its container.
Standalone tasks without a manager store own their disk until delete.
See [writable layer ownership](host/src/workload_root/README.md#writable-layer-ownership).
[Block importer](host/src/workload_root/mod.rs) · [Storage contract](../book/src/runkl/host-bind-mounts.md)

The agent reports that the guest namespaces and mounts are ready.
The host then runs the creation hooks before the agent enters the workload root.
A hook that changes the host bundle root requires live filesystem sharing.
For bundles with creation hooks, the CLI watches the source tree with Linux inotify and compares a digest of source paths, regular-file contents, inode identities, sizes and change times after the hooks return.
Creation requires enough inotify watches for the tree and fails on a detected change or queue overflow.
A host hook sees live host paths. An integrity check that depends on an immutable host view requires the operator to provide that view, including for filesystems with changes invisible to local inotify.
The temporary implementation requires the string annotation `"org.asterinas.runkl.host-create-container": "true"` for bundles with `createContainer` hooks.
These hooks execute in the host runtime namespace.
The agent executes `startContainer` hooks in the workload root and namespaces with the configured workload credentials.
[Host hooks](host/src/hooks.rs) · [Guest hook runner](agent/src/workload.rs)

## Tests

`make -C kernelet runkl-test` runs Rust lint and unit/doc tests, the CLI lifecycle
suite, Docker/Podman/containerd integration and the systemd developer-guide
examples. It creates a fresh manager root and retains logs and disks in
`kernelet/.build/runkl-test.*`. Run it inside the development image with KVM;
the guest validation uses only packaged images and cached dependencies.
The repository's kernelet CI includes it in `make -C kernelet test`.

For only the Rust checks, use `make -C kernelet/runkl check test`.

### Manager tests

In the privileged development environment with KVM, build an isolated Linux
host, install Ubuntu's container managers into the test root and boot it.

```sh
kernelet/runkl/tests/manager/build-kernel.sh
kernelet/runkl/tests/manager/prepare-root.sh
kernelet/runkl/tests/manager/boot.sh
```

The root preparation step unpacks the development image's prepared Ubuntu rootfs, including the offline Alpine archive. The VM has no network interface during validation.
Docker Engine, Podman and containerd import the same locally packaged Alpine image. The development Dockerfile pins its source digest. The Docker case runs an offline workload with its default OCI bundle and reads the three copied configuration files.
The test driver prints the manager commands and checks stdout, the manager's exit status and the guest-agent report.
The test driver also executes the manager examples from the book with the documented Alpine tag, sends commands to the interactive shells and checks their exit codes. The boot script prints the serial log and disk paths.
The disk retains the test transcripts under `/var/log/runkl`.
[Image reference](tests/manager/alpine-image.txt) · [Test driver](tests/manager/verify.py)

For a focused check inside a prepared VM, `python3 /opt/runkl/verify.py --case guide`
runs only the published manager examples; `--case guide-podman` selects Podman.
`tests/manager/boot-guide.py --disk DISK --kernel BZIMAGE --log LOG` boots a
disposable prepared disk through systemd and checks the guide commands without
a network interface. Unlike `boot.sh`, it exercises Ubuntu's service startup
and serial autologin. Builds use cached Rust dependencies offline; use
`make crates` explicitly when preparing dependencies outside the development image.

### Manager profiles

The containerd test mounts the imported image with its native snapshotter and passes `--config` to `ctr run`.
The config points `root.path` at that image and specifies the guest process and namespaces.
The runc shim receives the host proxy PID and reports the exit status to `ctr`. The guide also exercises the `io.containerd.runkl.v2` launcher, which selects the same upstream shim with a private `runc` command that forwards to runkl.

Podman 4.9 adds metadata bind mounts for `/etc/hostname` and `/run/.containerenv` even with external networking and cgroup management disabled.
The fixture registers a Podman precreate hook for the explicit `org.asterinas.runkl.profile=isolated-alpine` annotation.
Podman uses the hook to prepare a bundle for a diskless guest with its own process and network views and a private device filesystem.
The workload shares the guest PID namespace with the agent.
The agent gives the workload private mount, UTS, IPC and cgroup namespaces when requested.

The profile requires empty capability sets and `noNewPrivileges`.
The optional `install-profile` target installs `/etc/containers/containers.conf.d/90-runkl.conf`, which Podman loads automatically. The guide invokes Podman directly. The configuration supplies host-wide defaults for the runtime, hook and `/dev/shm` mount; `--security-opt=no-new-privileges` remains explicit because Podman 4.9 does not expose that default in `containers.conf`.
For other bundles, the validator checks the configured effective capability mask against the gains possible at exec.
With set-ID execution enabled it also accounts for setuid-root programs and interpreters shipped in the image.
It omits Podman's two generated metadata files, the host device policy and PID limit, the cgroup mount, and unsupported propagation and copy-up options of the default temporary filesystems. Mqueue mounts now reach the runtime, which warns and skips them pending Asterinas support. Tmpfs size data reaches the guest kernel.
The hook rejects unexpected sources or options for the two metadata destinations.
Other live bind mounts reach the runtime and fail validation there.
The fixture records the resulting OCI configuration on the VM's evidence disk.
[Profile implementation](host/examples/podman_profile.rs)

See [current runkl limitations](../book/src/runkl/limitation.md) for missing features, temporary compatibility behavior and guest-kernel limitations.
