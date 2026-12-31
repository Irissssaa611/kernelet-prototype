# Asterinas boot

From the repository root run `make -C kernelet asterinas`. The Python runner configures the workload, starts QEMU and checks serial records. Inside outer Linux, the compiled C launcher creates the sandbox and attaches the packaged guest initramfs. See `python3 run-asterinas.py --help` for runner arguments.

For batch runs, `ASTER_NATIVE_SERIAL` captures workload output from `ttyS2`. Outer Linux writes its boot and kernel messages to `host-console.log` on `ttyS0`, and PID 1 writes teardown records to `host-status.log` on `ttyS1`. Both host logs are under `ASTER_NATIVE_RUN`. Interactive runs use `ttyS0` for the terminal and its transcript.

The launcher reads an optional third `/asterinas.conf` line (`ramdisk_mib vsock_cid block block_ro`) and attaches the block file, RAM disk, and Vsock context in that order before boot. The [kernelet README](../../README.md) documents the corresponding `ASTER_*` settings.

Set `ASTER_TYPEDIO_SELFTEST=1` only for disposable block fixtures; the runner places `typedio.selftest` before `--`. CID and host-spin validation read the ABI exporter, matching the generated UAPI constants. A sandbox supports one Vsock attachment, with CIDs from 3 through `0xfffffffe`; zero disables it.
