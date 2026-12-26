# Linux userspace sandbox operations

The host C executables include `sandbox.h` and link `sandbox.c`. A sandbox handle owns its file descriptor and records forked carrier PIDs for cleanup. The caller owns the system descriptor and the registered image, which can serve several sandboxes. The launcher can attach an initramfs and console before starting carriers and inspect final stats before closing the handle.

The [UAPI header](../uapi/endovisor.h) supplies the ioctl layouts. The [kernel implementation](../sandbox.c) implements creation and descriptor operations. The [Asterinas launcher](../../tools/asterinas/launch-asterinas.c), isolation fixture and [PoC experiments](../../poc/README.md) link this userspace code. The runkl Rust helper calls the same UAPI independently.

## Vsock host applications and tests

`klet_vsock.h` / `klet_vsock.c` wrap the fixed-width ioctls in `../uapi/klet_vsock.h`. Open creates `/dev/klet-vsock` from `/sys/class/misc/klet-vsock/dev` if needed, so the tools work with the tiny outer Linux init. The fallback needs permission to create a character node; normal device access is controlled by its mode (0600 by default).

Build static tools with `make -C kernelet/endovisor/userspace` from the repository root. Output is `kernelet/.build/vsock-tools/`. `klet-vsock-listen PORT` and `klet-vsock-connect CID PORT` bridge one connection to stdin/stdout, half-closing transmit at stdin EOF. Every executable accepts `--help`.

`klet-vsock-test` is a self-checking host-loopback test. It covers bind conflicts, empty/nonblocking accept, backlog refusal, connected names/flags, a full 1 MiB pipe, poll transitions, blocking wakeups, full duplex, half-close, EOF, EPIPE, unknown CID, and cleanup. A 20-second watchdog prints FAIL if a wait hangs. From the repository root, the coordinator can run:

```sh
CARGO_NET_OFFLINE=true VDSO_LIBRARY_DIR=/root/linux_vdso \
LINUX_MIRROR=file:///opt/kernelet/linux \
make -C kernelet/endovisor/userspace qemu-test
```

This builds/stages the module and test in a separate initramfs, boots the existing QEMU harness, and checks `PASS klet-vsock ALL`, test exit 0, and clean module unload in `kernelet/.build/serial-vsock.log`. It does not need an Asterinas frontend.

## Benchmarks

`klet-vsock-bench` uses the host character device. `vsock_bench.c` is the static guest benchmark using only AF_VSOCK; `vsock-host-bench.c` is its native Linux AF_VSOCK host peer for VirtIO comparisons. They share `vsock-bench-common.h` and support the same CLI:

```text
PROGRAM {sink|source|echo|roundtrip} {listen PORT|connect CID PORT}
        [--bytes N|--seconds N] [--size N] [--fast]
```

Default transfer is 256 MiB with 64 KiB calls. Sink and echo finish at peer EOF. Example host sink: `klet-vsock-bench sink listen 8000`; guest source: `vsock_bench source connect 2 8000 --bytes 1073741824 --size 65536`. Reverse direction: guest `vsock_bench sink listen 8001`, host `klet-vsock-bench source connect 3 8001 --seconds 10 --size 65536`. Pair `echo listen` with `roundtrip connect` for request/response tests. Substitute `vsock-host-bench` for the host tool when measuring native VirtIO vsock.

Wire behavior is a raw stream with no header: source byte at absolute offset N is N modulo 251. Source shuts down send after the byte/time bound; sink validates and discards bytes until EOF and sends no response. Echo returns every byte unchanged then closes on EOF; roundtrip sends one message and checks its exact echo before continuing. Reports include PASS/FAIL, bytes, seconds, message size, and MiB/s. The source includes pattern generation and the sink includes verification in measured time; this is an end-to-end verified throughput benchmark, not a memcpy-only measurement. The source/header files are all in this directory and can be built without the host helper for either AF_VSOCK binary.

## Image integration tests and throughput

`make -C kernelet typedio-vsock-test` (from the repository root) builds static
`typedio-vsock-test.c` twice: a guest AF_VSOCK fixture and an outer Linux host
controller using `/dev/klet-vsock`. It runs 1 and 2 vCPUs. Each run requires
`PASS guest ALL`, `PASS host ALL`, and the normal runner's clean module unload.
Logs are in `kernelet/.build/typedio-vsock/cpu{1,2}/`.
The final guest retains a live socket and synchronizes with the host over it.
The controller signals the launcher's explicit `--vsock-kill-test` mode to issue
`KLET_KILL`; the surviving host peer must wake with EOF or reset. This exercises
forced sandbox teardown, including carrier stopping, without relying on guest
socket destructors. Multi-sandbox routing still has native host-model
coverage; this fixture uses one sandbox.

`make -C kernelet typedio-vsock-bench SMP=1` runs pre-filled, unverified streams
in both directions at 4 KiB, 16 KiB, 64 KiB, 256 KiB and 1 MiB, 8 GiB per case,
plus 200000 64-byte request/response round trips. Repeat with `SMP=2`. It prints
a table and writes `.build/typedio-vsock/bench-cpuN/results.csv`. The outer Linux
VM gets one more processor than the kernelet, so the host peer has its own.
Add `BENCHMARK=vsock/stream` to measure with the benchmark Linux configuration
and the `release-lto` image that the comparators use; the
[performance results](../../book/src/typedio/performance-results.md) were
measured that way. The controllers
are `typedio-vsock-bench-run.c`; the timed program is `vsock_bench.c` for guests
and `klet-vsock-bench.c` for host device peers. `--fast` initializes and faults
in buffers before timing, omitting byte pattern generation and verification.
The default without `--fast` still verifies stream contents. Timed regions
include the final half-close/EOF exchange, but exclude connection setup.

### Native Asterinas VirtIO comparison

Use the normal Asterinas development environment with KVM and `/dev/vhost-vsock`
available (load `vhost_vsock` on the host first). From the repository root:

```sh
export CARGO_NET_OFFLINE=true
export VDSO_LIBRARY_DIR=/root/linux_vdso
export LINUX_MIRROR=file:///opt/kernelet/linux
# Optional: prove the shared guest program is packaged in the kernelet Nix image.
make -C kernelet asterinas-initramfs BENCHMARK=vsock/stream
# Start all native host peers, then build/boot the native Asterinas VM:
SMP=1 kernelet/endovisor/userspace/bench-virtio-vsock.sh
# The same peers and guest program, with a native Linux VM as the guest:
GUEST=linux SMP=1 kernelet/endovisor/userspace/bench-virtio-vsock.sh
```

`GUEST=linux` boots the comparator Linux that `make -C kernelet
benchmark-linux-baseline` builds (set `BENCHMARK_LINUX_DIR` if its build tree
is elsewhere), with the same CPU model, memory, and Vsock device as the
Asterinas VM. That kernel configures VirtIO Vsock as modules; the helper
builds them and loads them from the initramfs.

The helper invokes `make run_kernel VSOCK=on BENCHMARK=vsock/stream AUTO_TEST=none
SMP=1` from the repository root. `tools/qemu_args.sh` assigns guest CID 3.
The Nix benchmark package builds the same canonical `vsock_bench.c` and header
through source links under `test/initramfs/src/benchmark/vsock`. The guest case
runs all eleven cases against native `vsock-host-bench` listeners on ports
9000 through 9010. No `/dev/klet-vsock` or TypedIO module is used in this run.
Success requires eleven guest `PASS vsock-bench` lines, `VIRTIO-VSOCK-BENCH:
PASS guest ALL`, and `VIRTIO-VSOCK-BENCH: PASS host ALL`. Host logs are in
`kernelet/.build/typedio-vsock/virtio-host/`. Record guest `MiB/s` for the ten
stream cases and `roundtrips/s` for the latency case. Repeat with `SMP=2`.
The scripts provide `--help` without starting builds or peers.

For individual comparisons, pair `vsock-host-bench sink listen PORT --fast`
with guest `vsock_bench source connect 2 PORT --bytes 8589934592 --size SIZE
--fast`. Reverse source/sink for host-to-guest; use echo/roundtrip and
`--size 64 --bytes 12800000 --fast` for latency. Keep sizes, volume, CPU model and
CPU count equal between TypedIO and VirtIO runs.
