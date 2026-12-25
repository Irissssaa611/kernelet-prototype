# Linux configuration and patches

The guest uses `config.fragment` and the carrier hooks in `patches/`.

The host, runkl manager and benchmark use the release in `version`.
The benchmark takes its full configuration from the [Asterinas Linux image](../test/benchmark/trends/README.md).
The smaller development and manager configurations below use the same sources.
All three configurations disable `DEBUG_PREEMPT` and `X86_DEBUG_FPU` to avoid
extra checks on every syscall return. The native benchmark comparator uses
the same two settings.

The endovisor requires user protection keys (PKU) to be disabled.
The Kernelet QEMU launchers hide PKU with `-cpu ...,-pku`.
On a dedicated host with PKU hardware, boot Linux with `nopku`.
This disables PKU for the entire host.
The CPU may still report `pku` in `/proc/cpuinfo`, but `ospke` must be absent.

The host must also support and enable the x86 no-execute (NX) bit.
The endovisor checks that Linux sets `_PAGE_NX` for a read-only `VM_READ` mapping.
If this check fails, the module refuses to load with `EOPNOTSUPP`.

## The configuration

`config.fragment` is what Kernelet needs of Linux v6.16 beyond
`tinyconfig`. `make config` (run by `make linux` once) starts from
`tinyconfig`, merges the fragment with the tree's own `merge_config.sh`, and
lets `olddefconfig` settle the rest. Editing the fragment makes the next
`make linux` reconfigure and rebuild.

What it turns on, by section (and one thing it keeps off: vsyscall
emulation, `X86_VSYSCALL_EMULATION`, through which a tenant could have Linux
run `gettimeofday`, `time` or `getcpu` for it without passing the syscall hook; the
endovisor refuses to load on a kernel built with it):

- the basics of a bootable 64-bit guest with a serial console, an initramfs,
  modules, `/proc`, `/sys`, `devtmpfs`, and the system calls the runtimes use;
- seccomp filters, because the syscall hook offers a carrier's system calls to the
  kernelet after seccomp;
- `PREEMPT_DYNAMIC` with full preemption by default. The scheduler and yield
  tests also boot `preempt=none` and `preempt=voluntary` to exercise the
  endovisor's host scheduling point.
- control groups and group scheduling for the CPU contention and fairness tests.
- `CONFIG_KERNELET`, the carrier hooks (`patches/`), which selects
  `PREEMPT_NOTIFIERS`;
- `RSEQ` and `RSEQ_SLICE_EXTENSION` for the concurrency-id brackets of
  `kernelet_switch_mm()` and optional carrier time slice extensions;
- `DEBUG_ATOMIC_SLEEP`, so that every memory test would see a service that
  slept under a raised preemption count;
- `BUG`, which `tinyconfig` turns off: without it every `WARN_ON()` in Linux
  is silent, and the tests' check that a log has no `WARNING:` would prove
  nothing; and `DEBUG_BUGVERBOSE`, so that a warning names its file and line;
- swap on virtio, `LRU_GEN`, compaction and transparent huge pages, so that
  `make -C poc mem-pressure` drives the reclaim paths a distribution kernel has.

[Carrier hooks and patch overview](../book/src/design/carrier-hooks.md)
explains the hooks and this configuration.

`runkl.config.fragment` is the self-contained host configuration for Docker,
Podman and containerd. Its marked base section must stay identical to
`config.fragment`; `make check-linux-config` verifies this. The remaining
section adds container-manager features and the disk and network drivers for
the manager VM. Pass this file directly as `FRAGMENT` when building its kernel.

## Development-image cache

The development image stores the Linux source archive under
`/opt/kernelet/linux` and a prepared runkl build under
`/opt/kernelet/linux/runkl-build`. A clean `make linux` restores the prepared
build when the requested fragment, Linux version, patches and compiler/linker
identities match its manifest. The cache includes `.config`, `bzImage`,
`Module.symvers`, generated headers and build tools, so `make module` can
compile a changed endovisor without rebuilding Linux. Restoration copies the
tree into the workspace; the shared cache is never used as a writable build
directory. With ordinary `make linux`, existing workspace trees always go
through Kbuild to account for local source edits. The manager workflow instead
reuses unchanged builds based on the maintained fragments, patches and build
inputs; it does not scan the unpacked Linux sources. After editing those sources
directly, use `make create-manager RUNKL_REBUILD_KERNEL=1`. See
[the manager build fixtures](../runkl/tests/manager/README.md).

A miss builds normally, unpacking the local source archive before considering
`LINUX_MIRROR`. Set `LINUX_CACHE` or `LINUX_SOURCE_CACHE` to choose other cache
locations. The Dockerfile runs `make cache-linux` to build and publish a new
cache; publishing refuses to overwrite an existing cache. Clearing `.build`
does not remove the development image's caches.

## Offline access to upstream commits

The development image includes a bare repository at `/opt/kernelet/linux/torvalds.git`
for extracting backports from [mainline Linux](https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/).
It starts from `v7.3`, excludes history through `v6.16` and fetches one extra generation of parents.
A branch may have forked before v6.16. Without its first commit's parent,
Git cannot reconstruct the change made by that commit.

To inspect a change offline, use its full commit ID.

```sh
commit=a70e9f647f501e36a6a092888b1ea7386b7c5664
git -C /opt/kernelet/linux/torvalds.git diff "$commit^" "$commit"
```

The build still starts from the Linux 6.16 release archive.
A shallow merge can hide commits on a side branch, even within the release range.
The image also fetches the pagefault guard change (`3a95a561f276`) and its parent explicitly.
Check availability with `git -C /opt/kernelet/linux/torvalds.git cat-file -e "$commit^1^{tree}"`.
Only missing objects require another source of Git history or a refreshed image.

## Files

| file | what it is |
|---|---|
| `version` | Linux release used by the build and manager |
| `config.fragment` | the configuration fragment |
| `runkl.config.fragment` | self-contained host configuration for runkl’s container managers |
| `patches/` | the [upstream rseq backport and carrier hooks](patches/README.md) |
