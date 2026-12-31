# Asterinas integration tests

From `kernelet/`, use `make asterinas-test` for one- and two-vCPU isolation and `make asterinas-console-test` for interactive console handling. The Python and shell checkers accept `--help`.

Both isolation-test sandboxes have a 16 MiB maximum. The single-vCPU sandbox starts with 16 MiB and the two-vCPU sandbox starts with 4 MiB. In both cases `MemTotal` is the maximum minus 256 KiB of frame metadata, or 16,128 KiB. After exercising local services, PID 1 checks that total, free memory, slab usage and allocation peak in `/proc/meminfo`.

## TypedIO block

Build without QEMU:

```sh
CARGO_NET_OFFLINE=true VDSO_LIBRARY_DIR=/root/linux_vdso LINUX_MIRROR=file:///opt/kernelet/linux \
  make stage-asterinas typedio-block-archive
```

Run on a machine with KVM (from `kernelet/`):

```sh
CARGO_NET_OFFLINE=true VDSO_LIBRARY_DIR=/root/linux_vdso LINUX_MIRROR=file:///opt/kernelet/linux \
  make typedio-block-test
```

The test runs writable and read-only attachments on one and two vCPUs. Each run must print `TYPEDIO-BLOCK: PASS all`; the runner requires the existing launcher’s successful workload, sandbox teardown and module-unload records, and rejects kernel warnings and failures. Logs are in `.build/typedio-block/{ram,file,block,external}-cpu{1,2}-ro{0,1}/`. `TYPEDIO-BLOCK: PASS backend matrix 1/2 vCPUs readwrite/readonly and module unload` is the final success line.

By default the matrix uses disposable RAM disks, regular files, and VirtIO block devices with 4096-byte logical and physical blocks. For the Linux block backend, create a **disposable** disk of at least 32 MiB (the test overwrites its contents):

```sh
truncate -s 64M /tmp/typedio-test.img
CARGO_NET_OFFLINE=true VDSO_LIBRARY_DIR=/root/linux_vdso LINUX_MIRROR=file:///opt/kernelet/linux \
  make typedio-block-test ASTER_BLOCK=/dev/vda \
  QEMU_EXTRA='-drive file=/tmp/typedio-test.img,if=virtio,format=raw'
```

The static PID 1 fixture `guest/typedio-block.c` tests varied offsets and sizes, flush/readback, aligned `O_DIRECT`, four concurrent buffered processes, eight concurrent `O_DIRECT` writers with flushes, range errors, read-only rejection, and ext2 file persistence across unmount/remount. The single-process direct-I/O case prints `SKIP O_DIRECT` if opening with that flag is unsupported. The concurrent case prints `SKIP concurrent O_DIRECT unsupported` for the same condition. Writable runs require success or an explicit skip for both direct-I/O cases, and the frontend staging/flush success marker. Asterinas currently accepts `O_DIRECT` on block files but uses the same BIO path as ordinary block-file access; this test does not claim a distinct cache bypass. The archive includes an ext2 image made by the development host’s `mke2fs`, so no formatter is required inside Asterinas. RAM-disk flush tests ordering, not power-loss durability. The runner accepts `--help`.

## TypedIO Vsock

`test-typedio-vsock.py` runs paired guest/host AF_VSOCK regression fixtures on one and two vCPUs. `bench-typedio-vsock.py` runs both stream directions and a request/response case, prints a result table and writes CSV. Invoke them through `make typedio-vsock-test` and `typedio-vsock-bench`; their `--help` options describe standalone arguments. Both use the normal Asterinas runner to check guest exit and module teardown.

The block runner sets `ASTER_TYPEDIO_SELFTEST=1` on every run, enabling the `typedio.selftest` kernel flag. Its frontend probe stages 384 writes and then flushes, exceeding queue and drain budgets; no-flush writable targets must report the explicit staging/barrier skip.

The block selftest also transfers 512-byte subpage buffers and verifies 257-page and 33-segment BIOs, including single completion and a following flush when supported. Vsock requires the short `EPOLLET` peek and concurrent `SHUT_RD` markers; these probes run in both local pipe directions. Native driver tests (`python3 -m unittest discover -s test/integration -p 'test_*.py'`) verify flag placement and fixture coverage without QEMU.
