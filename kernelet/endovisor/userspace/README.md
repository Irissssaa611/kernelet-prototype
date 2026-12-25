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
        [--bytes N|--seconds N] [--size N]
```

Default transfer is 256 MiB with 64 KiB calls. Sink and echo finish at peer EOF. Example host sink: `klet-vsock-bench sink listen 8000`; guest source: `vsock_bench source connect 2 8000 --bytes 1073741824 --size 65536`. Reverse direction: guest `vsock_bench sink listen 8001`, host `klet-vsock-bench source connect 3 8001 --seconds 10 --size 65536`. Pair `echo listen` with `roundtrip connect` for request/response tests. Substitute `vsock-host-bench` for the host tool when measuring native VirtIO vsock.

Wire behavior is a raw stream with no header: source byte at absolute offset N is N modulo 251. Source shuts down send after the byte/time bound; sink validates and discards bytes until EOF and sends no response. Echo returns every byte unchanged then closes on EOF; roundtrip sends one message and checks its exact echo before continuing. Reports include PASS/FAIL, bytes, seconds, message size, and MiB/s. The source includes pattern generation and the sink includes verification in measured time; this is an end-to-end verified throughput benchmark, not a memcpy-only measurement. The source/header files are all in this directory and can be built without the host helper for either AF_VSOCK binary.
