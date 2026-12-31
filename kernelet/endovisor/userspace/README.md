# Linux userspace sandbox operations

The host C executables include `sandbox.h` and link `sandbox.c`. A sandbox handle owns its file descriptor and records forked carrier PIDs for cleanup. The caller owns the system descriptor and the registered image, which can serve several sandboxes. The launcher can attach an initramfs and console before starting carriers and inspect final stats before closing the handle.

The [UAPI header](../uapi/endovisor.h) supplies the ioctl layouts. The [kernel implementation](../sandbox.c) implements creation and descriptor operations. The [Asterinas launcher](../../tools/asterinas/launch-asterinas.c), isolation fixture and [PoC experiments](../../poc/README.md) link this userspace code. The runkl Rust helper calls the same UAPI independently.

## Vsock host applications and tests

`klet_vsock.h` / `klet_vsock.c` wrap the fixed-width ioctls in `../uapi/klet_vsock.h`. Open creates `/dev/klet-vsock` from `/sys/class/misc/klet-vsock/dev` if needed, so the tools work with the tiny outer Linux init. The fallback needs permission to create a character node; normal device access is controlled by its mode (0600 by default).

Build static tools with `make -C endovisor/userspace` from `kernelet/`. Output is `.build/vsock-tools/`. `klet-vsock-listen PORT` and `klet-vsock-connect CID PORT` bridge one connection to stdin/stdout, half-closing transmit at stdin EOF. `klet-vsock-bridge.c` builds both bridge tools; every executable accepts `--help`.

`klet-vsock-test` is a self-checking host-loopback test. It covers bind conflicts, empty/nonblocking accept, backlog refusal, connected names/flags, a full 1 MiB pipe, poll transitions, blocking wakeups, full duplex, half-close, EOF, EPIPE, unknown CID, and cleanup. A 20-second watchdog prints FAIL if a wait hangs. From `kernelet/`, run:

```sh
CARGO_NET_OFFLINE=true VDSO_LIBRARY_DIR=/root/linux_vdso \
LINUX_MIRROR=file:///opt/kernelet/linux \
make -C endovisor/userspace qemu-test
```

This builds/stages the module and test in a separate initramfs, boots the existing QEMU harness, and checks `PASS klet-vsock ALL`, test exit 0, and clean module unload in `.build/serial-vsock.log`. It does not need an Asterinas frontend.

## Benchmarks

`vsock-bench.c` builds the static `vsock_bench` and `vsock-host-bench` AF_VSOCK programs, and `klet-vsock-bench` for `/dev/klet-vsock` with `KLET_BENCH`. `vsock-bench-matrix.h` defines their shared case matrix. The programs support the same CLI:

```text
PROGRAM {sink|source|echo|roundtrip} {listen PORT|connect CID PORT}
        [--bytes N|--seconds N] [--size N] [--fast]
```

Default transfer is 256 MiB with 64 KiB calls. Sink and echo finish at peer EOF. Example host sink: `klet-vsock-bench sink listen 8000`; guest source: `vsock_bench source connect 2 8000 --bytes 1073741824 --size 65536`. Reverse direction: guest `vsock_bench sink listen 8001`, host `klet-vsock-bench source connect 3 8001 --seconds 10 --size 65536`. Pair `echo listen` with `roundtrip connect` for request/response tests. Substitute `vsock-host-bench` for the host tool when measuring native VirtIO vsock.

The wire is a raw stream with no header. Every mode initializes and faults in its buffers before timing. Without `--fast`, source byte at absolute offset N is N modulo 251, and sinks and round trips verify bytes inside the timed region. With `--fast`, sources send the constant `0xa5` fill and receivers skip verification; both peers must agree on the mode. Source shuts down send at the byte/time bound, sink reads until EOF, and echo returns bytes unchanged. Reports include PASS/FAIL, bytes, seconds, message size, MiB/s, `fast`, and `roundtrips/s`.

## Image integration tests and throughput

`make typedio-vsock-test` (from `kernelet/`) builds static `typedio-vsock-test.c` twice: a guest AF_VSOCK fixture and an outer Linux host controller using `/dev/klet-vsock`. It runs 1 and 2 vCPUs. Each run requires `PASS guest ALL`, `PASS host ALL`, and the normal runner’s clean module unload. Logs are in `.build/typedio-vsock/cpu{1,2}/`. The final guest retains a live socket and synchronizes with the host over it. The controller signals the launcher’s explicit `--kill-on-sigusr1` mode (expected launcher exit status 75) to issue `KLET_KILL`; the surviving host peer must wake with EOF or reset. This exercises forced sandbox teardown, including carrier stopping, without relying on guest socket destructors. Multi-sandbox routing still has native host-model coverage; this fixture uses one sandbox.

`make typedio-vsock-bench SMP=1` runs pre-filled, unverified streams in both directions at 4 KiB, 16 KiB, 64 KiB, 256 KiB and 1 MiB, 8 GiB per case, plus 200000 64-byte request/response round trips. Repeat with `SMP=2`. It prints a table and writes `.build/typedio-vsock/bench-cpuN/results.csv`. The outer Linux VM gets one more processor than the kernelet, to provide capacity for the host peer; threads are not pinned to physical cores. Add `BENCHMARK=vsock/stream` to measure with the benchmark Linux configuration and the `release-lto` image that the comparators use; the [performance results](../../book/src/typedio/performance-results.md) were measured that way. The controllers are `typedio-vsock-bench-run.c`; the timed program is built from `vsock-bench.c` for both transports. `--fast` omits byte-pattern generation and verification, as described above. The default without `--fast` still verifies stream contents. Timed regions include the final half-close/EOF exchange, but exclude connection setup.

### Native VirtIO comparison (Asterinas or Linux guest)

Use the normal Asterinas development environment with KVM and `/dev/vhost-vsock` available (load `vhost_vsock` on the host first). From `kernelet/`:

```sh
export CARGO_NET_OFFLINE=true
export VDSO_LIBRARY_DIR=/root/linux_vdso
export LINUX_MIRROR=file:///opt/kernelet/linux
# Optional: prove the shared guest program is packaged in the kernelet Nix image.
make asterinas-initramfs BENCHMARK=vsock/stream
# Start all native host peers, then build/boot the native Asterinas VM:
SMP=1 endovisor/userspace/bench-virtio-vsock.sh
# The same peers and guest program, with a native Linux VM as the guest:
GUEST=linux SMP=1 endovisor/userspace/bench-virtio-vsock.sh
```

`GUEST=linux` boots the comparator Linux that `make benchmark-linux-baseline` builds (set `BENCHMARK_LINUX_DIR` if its build tree is elsewhere), with the same CPU model, memory, and Vsock device as the Asterinas VM. That kernel configures VirtIO Vsock as modules; the helper builds them and loads them from the initramfs.

For the default `GUEST=asterinas`, the helper invokes `make run_kernel VSOCK=on BENCHMARK=vsock/stream AUTO_TEST=none SMP=1` from the enclosing repository, and `../tools/qemu_args.sh` assigns guest CID 3. The Nix package dynamically links the canonical `vsock-bench.c`; `../test/initramfs/src/benchmark/vsock/stream/run.sh` drives the eleven cases. With `GUEST=linux`, the helper starts QEMU itself with `guest-cid=3`, runs the statically linked guest benchmark through `typedio-vsock-bench-guest`, and records the console in `.build/typedio-vsock/virtio-linux/serial.log`.

Both guests run eleven cases against native `vsock-host-bench` listeners on ports 9000 through 9010. Success includes eleven guest `PASS vsock-bench` lines, `VIRTIO-VSOCK-BENCH: PASS guest ALL` for Asterinas or `TYPEDIO-VSOCK-BENCH: PASS guest ALL` for Linux, and `VIRTIO-VSOCK-BENCH: PASS host ALL` from the helper. Host logs are in `.build/typedio-vsock/virtio-host/`. Record guest MiB/s for the ten stream cases and round trips per second for latency; repeat with `SMP=2`. The helper accepts `--help` without starting builds or peers.

For individual comparisons, pair `vsock-host-bench sink listen PORT --fast` with guest `vsock_bench source connect 2 PORT --bytes 8589934592 --size SIZE --fast`. Reverse source/sink for host-to-guest; use echo/roundtrip and `--size 64 --bytes 12800000 --fast` for latency. Keep sizes, volume, CPU model and CPU count equal between TypedIO and VirtIO runs.

`make install-uapi DESTDIR=/staging PREFIX=/usr` installs `endovisor.h`, `klet_vsock.h`, and the generated ABI header together under `/usr/include/kernelet`. The named `klet_device` union fields are `ramdisk_bytes`, `vsock_cid`, and `reserved`; no `value` alias remains.

The guest Vsock edge test checks that a short `MSG_PEEK` does not re-notify queued data and races `SHUT_RD` with an empty blocking receive; it requires EOF without a lost wakeup. The block integration matrix and its 4 KiB target are described in the [integration README](../../test/integration/README.md).
