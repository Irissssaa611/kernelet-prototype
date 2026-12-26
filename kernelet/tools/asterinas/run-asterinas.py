# SPDX-License-Identifier: MPL-2.0
"""Configure writes CONFIG and its sibling modules/order. Configure and run the packaged Asterinas /init in a kernelet."""

import json
import os
import re
import shlex
import subprocess
import sys
from pathlib import Path

GRANT_UNIT_MIB = 2
SLOTS_PER_PAGE = 4096 // 64


def rounded_grant_mib(mib):
    return ((mib + GRANT_UNIT_MIB - 1) // GRANT_UNIT_MIB) * GRANT_UNIT_MIB


def typedio_constants():
    """Read CID and spin limits shared with endovisor/uapi/klet_vsock.h."""
    import importlib.util
    path = Path(__file__).resolve().parents[2] / "typedio/core/export_abi.py"
    spec = importlib.util.spec_from_file_location("typedio_abi", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    names = ["VSOCK_FIRST_GUEST_CID", "VSOCK_CID_ANY", "VSOCK_SPIN_DEFAULT_US", "VSOCK_SPIN_MAX_US"]
    return {line.split()[1][4:]: int(line.split()[2].rstrip("U"))
            for line in module.generate_header(selected=names).splitlines()
            if line.startswith("#define TIO_")}


def configure(path, archive):
    env = os.environ
    auto = env.get("AUTO_TEST") or "none"
    bench = env.get("BENCHMARK") or "none"
    commands = {
        "none": "",
        "boot": "/test/boot_hello.sh",
        "regression": "/test/run_regression_test.sh",
        "conformance": "/opt/run_conformance_test.sh",
    }
    if auto == "vsock":
        sys.exit("AUTO_TEST=vsock requires a guest vsock transport and host peers")
    if auto not in commands:
        sys.exit(f"unknown AUTO_TEST {auto!r}")
    command = commands[auto]
    if bench != "none":
        if auto != "none":
            sys.exit("choose one of AUTO_TEST or BENCHMARK")
        command = f"/benchmark/common/bench_runner.sh {shlex.quote(bench)} asterinas"
    command = env.get("ASTER_COMMAND") or command
    # Match the native run.boot environment in the workspace OSDK.toml.
    params = [
        "rdinit=/init",
        "console=ttyS0",
        f"loglevel={env.get('LOG_LEVEL') or 'error'}",
        "SHELL=/bin/sh",
        "LOGNAME=root",
        "HOME=/",
        "USER=root",
        "PATH=/bin:/benchmark",
    ]
    if env.get("ASTER_TYPEDIO_SELFTEST") == "1":
        params.append("typedio.selftest")
    limits = typedio_constants()
    guest_spin = env.get("ASTER_VSOCK_SPIN", "1")
    if guest_spin not in ("0", "1"):
        sys.exit("ASTER_VSOCK_SPIN must be 0 or 1")
    host_spin_us = int(env.get("ASTER_HOST_VSOCK_SPIN_US") or limits["VSOCK_SPIN_DEFAULT_US"])
    if not 0 <= host_spin_us <= limits["VSOCK_SPIN_MAX_US"]:
        sys.exit(f"ASTER_HOST_VSOCK_SPIN_US must be between 0 and {limits['VSOCK_SPIN_MAX_US']}")
    if guest_spin == "0":
        params.append("typedio_vsock_spin=0")
    # Older externally supplied archives still use this flag to select fixtures.
    if env.get("ASTER_INITRAMFS"):
        params.append("KERNELET_TEST=1")
    defaults = {
        "CONFORMANCE_TEST_SUITE": "ltp",
        "CONFORMANCE_TEST_WORKDIR": "/tmp",
        "CONFORMANCE_TEST_SELECTOR": "",
        "CONFORMANCE_TEST_GVISOR_FILTER": "",
        "CONFORMANCE_TEST_EXTRA_BLOCKLISTS": "",
        "PJDFSTEST_FS_TYPE": "ext2",
        "XFSTESTS_FS_TYPE": "ext2",
        "XFSTESTS_RUNLIST": "short.list",
        "XFSTESTS_TEST_DEV": "/dev/vde",
        "XFSTESTS_SCRATCH_DEV": "/dev/vdf",
        "INTEL_TDX": "0",
    }
    settings = {key: env.get(key, default) for key, default in defaults.items()}
    for key, value in settings.items():
        if any(c.isspace() or c == '"' for c in value):
            sys.exit(f"unsupported whitespace or quotation mark in {key}")
        params.append(f"{key}={value}")
    if command:
        # The native /init hands its arguments to "script -c" and then powers
        # off. Report the workload status before that poweroff overwrites it.
        params.extend([
            "--",
            f"/bin/sh -c {shlex.quote(command)}; klet_status=$?;",
            "grep '^KerneletGrantPeak:' /proc/meminfo;",
            "printf '\\nKLET-WORKLOAD-EXIT %d\\n' \"$klet_status\"",
        ])
    line = " ".join(params)
    if "\n" in line or "\r" in line or len(line.encode()) >= 4096:
        sys.exit("native kernel command line is too long or contains a newline")
    cpus = int(env.get("SMP") or 1)
    mib = int(env["ASTER_MEMORY_MIB"])
    initial = int(env.get("ASTER_MEMORY_INITIAL_MIB") or mib)
    if not 1 <= cpus <= 8:
        sys.exit("SMP must be between 1 and 8")
    if not 1 <= mib <= 4096:
        sys.exit("ASTER_MEMORY_MIB must be between 1 and 4096")
    if not 1 <= initial <= mib:
        sys.exit("ASTER_MEMORY_INITIAL_MIB must be between 1 and ASTER_MEMORY_MIB")
    if rounded_grant_mib(initial) * SLOTS_PER_PAGE <= rounded_grant_mib(mib):
        sys.exit("After rounding up to 2 MiB, ASTER_MEMORY_INITIAL_MIB must cover "
                 "metadata for the entire grant and at least one data page")
    max_tasks = int(env.get("ASTER_MAX_TASKS") or 1024)
    if not 1 <= max_tasks <= 0xffffffff:
        sys.exit("invalid ASTER_MAX_TASKS")
    ramdisk = int(env.get("ASTER_RAMDISK_MIB") or 0)
    cid = int(env.get("ASTER_VSOCK_CID") or 0)
    block = env.get("ASTER_BLOCK") or "-"
    block_ro = int(env.get("ASTER_BLOCK_RO") or 0)
    if block_ro not in (0, 1):
        sys.exit("ASTER_BLOCK_RO must be 0 or 1")
    if not 0 <= ramdisk <= 1024:
        sys.exit("ASTER_RAMDISK_MIB must be between 0 and 1024")
    if cid and not limits["VSOCK_FIRST_GUEST_CID"] <= cid < limits["VSOCK_CID_ANY"]:
        sys.exit("ASTER_VSOCK_CID must be between 3 and 0xfffffffe (0 disables Vsock)")
    if any(c.isspace() for c in block) or len(block.encode()) >= 4096:
        sys.exit("ASTER_BLOCK must be a path without whitespace, shorter than 4096 bytes")
    path.write_text(f"{cpus} {mib} {int(not command)} {max_tasks} {initial}\n{line}\n"
                    f"{ramdisk} {cid} {block} {block_ro}\n")
    (path.parent / "modules" / "order").write_text(
        f"endovisor.ko vsock_spin_us={host_spin_us}\n")
    # The development container can run as a different UID from the checkout owner.
    checkout = Path(__file__).resolve().parents[3]
    revision = subprocess.check_output(
        ["git", "-C", checkout, "-c", f"safe.directory={checkout}", "rev-parse", "HEAD"],
        text=True,
    ).strip()
    manifest = {
        "revision": revision,
        "archive": str(archive.resolve(strict=True)),
        "size_bytes": archive.stat().st_size,
        "command": command,
        "guest_vcpus": cpus,
        "guest_memory_mib": mib,
        "guest_memory_initial_mib": initial,
        "max_tasks": max_tasks,
        "typedio": {"ramdisk_mib": ramdisk, "vsock_cid": cid, "vsock_guest_spin": guest_spin == "1", "vsock_host_spin_us": host_spin_us, "block": block, "read_only": bool(block_ro)},
    }
    if not env.get("ASTER_INITRAMFS"):
        manifest["build_options"] = {
            "TARGET_ARCH": env.get("TARGET_ARCH", "x86_64"),
            "SMP": cpus,
            "BENCHMARK": bench,
            "ENABLE_REGRESSION_TEST": "true" if auto == "regression" else env.get("ENABLE_REGRESSION_TEST", "false"),
            "ENABLE_CONFORMANCE_TEST": "true" if auto == "conformance" else env.get("ENABLE_CONFORMANCE_TEST", "false"),
            "CONFORMANCE_TEST_SUITE": settings["CONFORMANCE_TEST_SUITE"],
            "CONFORMANCE_TEST_WORKDIR": settings["CONFORMANCE_TEST_WORKDIR"],
            "CONFORMANCE_TEST_SELECTOR": settings["CONFORMANCE_TEST_SELECTOR"],
            "REGRESSION_TEST_PLATFORM": env.get("REGRESSION_TEST_PLATFORM", "asterinas"),
            "DNS_SERVER": env.get("DNS_SERVER", "none"),
            "INITRAMFS_SKIP_GZIP": env.get("INITRAMFS_SKIP_GZIP", "0"),
        }
    (path.parent.parent / "run.json").write_text(json.dumps(manifest, indent=2) + "\n")


def run(config, log, timeout, qemu):
    interactive = config.read_text().splitlines()[0].split()[2] == "1"
    host_status = config.parent.parent / "host-status.log"
    host_console = config.parent.parent / "host-console.log"
    host_logs = [host_status] if interactive else [host_status, host_console]
    for path in host_logs:
        if log.resolve() == path.resolve():
            sys.exit(f"ASTER_NATIVE_SERIAL must be separate from {path}")
    log.parent.mkdir(parents=True, exist_ok=True)
    for path in [log, *host_logs]:
        path.unlink(missing_ok=True)

    # QEMU parses a comma in a chardev option even inside a single argv entry.
    def file_backend(name, path):
        return f"file,id={name},path={str(path).replace(',', ',,')}"

    if interactive:
        log_path = str(log).replace(",", ",,")
        backend = f"stdio,id=terminal,signal=off,logfile={log_path}"
    else:
        backend = file_backend("terminal", host_console)
    serial = [
        "-chardev", backend, "-serial", "chardev:terminal",
        "-chardev", file_backend("hoststatus", host_status), "-serial", "chardev:hoststatus",
    ]
    if not interactive:
        serial.extend(["-chardev", file_backend("workload", log), "-serial", "chardev:workload"])
    subprocess.run(qemu + serial, check=True, timeout=None if interactive else timeout)
    # Only the outer Linux PID 1 writes the teardown records on ttyS1.
    required = [
        b"INIT: /tests/10-native exited 0",
        b"INIT: unloaded endovisor",
        b"INIT: done",
    ]
    records = host_status.read_bytes().splitlines()
    if [line for line in records if line in required] != required:
        sys.exit(f"incomplete host teardown, see {host_status}")
    statuses = []
    with log.open("rb") as serial:
        for line in serial:
            line = line.rstrip(b"\r\n")
            if re.fullmatch(rb"KLET-WORKLOAD-EXIT \d+", line):
                statuses.append(line)
    if not interactive:
        if len(statuses) != 1:
            sys.exit(f"expected one workload exit record, got {statuses!r}, see {log}")
        code = int(statuses[0].split()[-1])
        if code:
            print(f"Asterinas workload exited {code}, see {log}", file=sys.stderr)
            sys.exit(code if code <= 255 else 1)
    print(f"Asterinas workload passed. Serial log: {log}")


if sys.argv[1:] == ["--help"]:
    print('Usage: run-asterinas.py configure CONFIG ARCHIVE | run CONFIG SERIAL_LOG TIMEOUT QEMU [QEMU_ARGS...]\nConfigure writes CONFIG and its sibling modules/order. Configure and run the packaged Asterinas /init in a kernelet. Select the guest command with ASTER_COMMAND, AUTO_TEST or BENCHMARK. Set ASTER_VSOCK_SPIN=0 to disable guest spinning; ASTER_HOST_VSOCK_SPIN_US sets the host limit (default 20, 0 disables).')
    sys.exit(0)

if sys.argv[1] == "configure":
    configure(Path(sys.argv[2]), Path(sys.argv[3]))
elif sys.argv[1] == "run":
    run(Path(sys.argv[2]), Path(sys.argv[3]), int(sys.argv[4]), sys.argv[5:])
else:
    sys.exit("expected configure or run")
