# Asterinas integration tests

From `kernelet/`, use `make asterinas-test` for one- and two-vCPU isolation and `make asterinas-console-test` for interactive console handling. The Python and shell checkers accept `--help`.

Both isolation-test sandboxes have a 16 MiB maximum.
The single-vCPU sandbox starts with 16 MiB and the two-vCPU sandbox starts with 4 MiB.
In both cases `MemTotal` is the maximum minus 256 KiB of frame metadata, or 16,128 KiB.
After exercising local services, PID 1 checks that total, free memory, slab usage and allocation peak in `/proc/meminfo`.

## TypedIO block

Build without QEMU:

```sh
CARGO_NET_OFFLINE=true VDSO_LIBRARY_DIR=/root/linux_vdso LINUX_MIRROR=file:///opt/kernelet/linux \
  make -C kernelet image typedio-block-archive
```

Run on a machine with KVM (from the repository root):

```sh
CARGO_NET_OFFLINE=true VDSO_LIBRARY_DIR=/root/linux_vdso LINUX_MIRROR=file:///opt/kernelet/linux \
  make -C kernelet typedio-block-test
```

The test runs writable and read-only attachments on one and two vCPUs. Each run
must print `TYPEDIO-BLOCK: PASS all`; the runner requires the existing launcher’s
successful workload, sandbox teardown and module-unload records, and rejects
kernel warnings and failures. Logs are in `.build/typedio-block/cpu{1,2}-ro{0,1}/`.
`PASS matrix 1/2 vCPUs readwrite/readonly and module unload` is the final success line.

The default uses fresh 64 MiB RAM disks. For the Linux block backend, create a
**disposable** disk of at least 32 MiB (the test overwrites its contents):

```sh
truncate -s 64M /tmp/typedio-test.img
CARGO_NET_OFFLINE=true VDSO_LIBRARY_DIR=/root/linux_vdso LINUX_MIRROR=file:///opt/kernelet/linux \
  make -C kernelet typedio-block-test ASTER_BLOCK=/dev/vda \
  QEMU_EXTRA='-drive file=/tmp/typedio-test.img,if=virtio,format=raw'
```

The static PID 1 fixture `guest/typedio-block.c` tests varied offsets and sizes,
flush/readback, aligned `O_DIRECT`, four concurrent processes, range errors,
read-only rejection, and ext2 file persistence across unmount/remount. An explicit
`SKIP O_DIRECT` is allowed only when opening with that flag is unsupported.
Asterinas currently accepts `O_DIRECT` on block files but uses the same BIO path
as ordinary block-file access; this test does not claim a distinct cache bypass.
The archive includes an ext2 image made by the development host's `mke2fs`, so no
formatter is required inside Asterinas. RAM-disk flush tests ordering, not
power-loss durability. The runner accepts `--help`.

`test-typedio-vsock.py` runs paired guest/host AF_VSOCK regression fixtures on
one and two vCPUs. `bench-typedio-vsock.py` runs both stream directions and a
request/response case, prints a result table and writes CSV. Invoke them through
`make -C kernelet typedio-vsock-test` and `typedio-vsock-bench`; their `--help`
options describe standalone arguments. Both use the normal Asterinas runner to
check guest exit and module teardown.
