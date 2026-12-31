#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Run or resume one pass through the native Asterinas benchmark inventory."""

import argparse
import atexit
import fcntl
import json
import math
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
from collections import Counter
from contextlib import contextmanager
from functools import cache
from pathlib import Path



KERNELET = Path(__file__).resolve().parents[2]
BENCHMARKS = KERNELET.parent / "test/initramfs/src/benchmark"
BLOCKLIST = KERNELET / "test/benchmark/benchmark-blocklist.yaml"
FIO_RESULT_BEGIN = "FIO_RESULT_BEGIN"
FIO_RESULT_END = "FIO_RESULT_END"
NUMBER = re.compile(r"[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[Ee][+-]?\d+)?")


def fio_measurement(rule, serial):
    """Read a metric from one successful single-job FIO result.

    This applies the checks of test/initramfs/src/benchmark/fio/common/parse_result.sh.
    Keep a native Python parser so trend analysis needs neither jq nor temporary files.
    """
    direction = rule["direction"]
    if direction not in ("read", "write", "randread", "randwrite"):
        raise ValueError(f"invalid FIO result direction {direction!r}")
    lines = [line.rstrip("\r") for line in serial.splitlines()]
    if lines.count(FIO_RESULT_BEGIN) != 1 or lines.count(FIO_RESULT_END) != 1:
        raise ValueError("expected exactly one complete FIO result block")
    begin, end = lines.index(FIO_RESULT_BEGIN), lines.index(FIO_RESULT_END)
    # The enclosing Linux kernel can print its own lines inside the block.
    block = [line for line in lines[begin + 1:end] if not line.startswith("kernelet:")]
    try:
        report = json.loads("\n".join(block))
    except json.JSONDecodeError as error:
        raise ValueError(f"invalid FIO result block: {error}") from error
    if not isinstance(report, dict):
        raise ValueError("FIO result must be an object")
    jobs = report.get("jobs")
    if not isinstance(jobs, list) or len(jobs) != 1 or not isinstance(jobs[0], dict):
        raise ValueError("expected exactly one FIO job")
    job = jobs[0]
    if job.get("error") != 0:
        raise ValueError("FIO job failed")
    options = job.get("job options", {})
    global_options = report.get("global options", {})
    result = job.get(direction.removeprefix("rand"), {})
    if not all(isinstance(value, dict) for value in (options, global_options, result)):
        raise ValueError("malformed FIO job result")
    configured = options.get("rw", global_options.get("rw"))
    if configured != direction:
        raise ValueError("FIO job direction does not match the result configuration")
    metric = rule.get("metric", "bandwidth")
    if metric == "bandwidth":
        value, scale = result.get("bw_bytes"), 1_000_000
    elif metric == "iops":
        value, scale = result.get("iops"), 1
    elif metric == "latency":
        latency = result.get("lat_ns")
        value = latency.get("mean") if isinstance(latency, dict) else None
        scale = 1000
    else:
        raise ValueError(f"unknown FIO metric {metric!r}")
    if type(value) not in (int, float) or not 0 < value <= sys.float_info.max:
        raise ValueError(f"FIO {metric} must be a positive finite number")
    if metric == "bandwidth":
        return value / scale, f"{direction} bw_bytes={value}"
    return value / scale, f"{direction} {metric}={value / scale}"


def measurement(spec, serial):
    rule = spec["result_extraction"]
    parser = rule.get("parser", "text")
    if parser == "fio_json":
        return fio_measurement(rule, serial)
    if parser != "text":
        raise ValueError(f"unknown result parser {parser!r}")
    return text_measurement(rule, spec["chart"]["unit"], serial)


def text_measurement(rule, unit, serial):
    # lmdd and its shell label write separately. The enclosing Linux kernel
    # can print shutdown messages between the label and the guest's result.
    serial = re.sub(r"(?m)^((?:lmdd result|Simple syscall): )(?:kernelet:[^\n]*\n)+(?=[0-9])", r"\1", serial)
    lines = serial.splitlines()
    pattern = re.compile(rule["search_pattern"])
    matches = [line for line in lines if pattern.search(line)]
    occurrence = rule.get("nth_occurrence", 1)
    if len(matches) < occurrence:
        raise ValueError(f"Missing output matching {pattern.pattern}")
    line = matches[occurrence - 1]
    fields = line.split()
    column = rule["result_index"]
    field = fields[-1 if column == "NF" else int(column) - 1]
    # SQLite prints durations as e.g. "1.23s".
    number = field.removesuffix("s") if unit == "second" else field
    if not NUMBER.fullmatch(number) or not math.isfinite(float(number)):
        raise ValueError(f"invalid measurement: {field}")
    return float(number), line


def measurements(specs, log):
    serial = log.read_text(errors="replace")
    return {name: {"value": measurement(spec, serial)[0], "unit": spec["chart"]["unit"]}
            for name, spec in specs.items()}


@cache
def linux_baseline(source):
    """Build the native comparator once per collection, before measuring it."""
    make = ["make", "--no-print-directory", "-C", source / "kernelet"]
    image = subprocess.check_output(
        [*make, "-s", "--eval=print-baseline: ; @printf '%s\\n' '$(BENCHMARK_LINUX_BZIMAGE)'",
         "print-baseline"], text=True,
    ).strip()
    # Older --source checkouts boot the cached image directly.
    if not image:
        return Path("/opt/linux_binary_cache/vmlinuz")
    subprocess.run([*make, "benchmark-linux-baseline"], check=True)
    return (source / "kernelet" / image).resolve(strict=True)


def disk_kind(name):
    if name.startswith("fio/raw_"):
        return "raw"
    script = BENCHMARKS / name / "run.sh"
    if script.is_file() and "/ext2" in script.read_text():
        return "ext2"
    return None


def disk_settings(system, kind):
    backends = {
        "kernelet": "TypedIO Block on outer Linux tmpfs",
        "asterinas": "VirtIO on host tmpfs",
        "linux": "VirtIO on host tmpfs",
        "gvisor": "host loopback on tmpfs",
    }
    settings = {"disk_backend": backends[system], "disk_kind": kind,
                "disk_mib": 1025 if kind == "raw" else 2048, "tmpfs_noswap": True}
    if system in ("linux", "asterinas"):
        settings.update(iommu=False, qemu_cache="writeback")
    return settings


@cache
def disk_template(kind):
    """Expand the same pristine image into a private tmpfs for each VM boot."""
    if template := os.getenv("KERNELET_DISK_TEMPLATE"):
        return Path(template).resolve(strict=True)
    temp = tempfile.TemporaryDirectory(prefix="kernelet-disk-", dir="/tmp")
    atexit.register(temp.cleanup)
    image = Path(temp.name) / "disk.img"
    if kind == "raw":
        with image.open("wb") as file:
            subprocess.run(["sh", BENCHMARKS / "fio/common/prepare_raw_disk.sh"], stdout=file, check=True)
    else:
        make_test_disk(image)
    subprocess.run(["gzip", "-1", "-n", image], check=True)
    return image.with_suffix(".img.gz")


def benchmark_settings(name, cpus):
    cpu, machine, outer_cpus, memory, grant = subprocess.check_output(
        ["make", "-s", "--no-print-directory", "-C", KERNELET,
         f"BENCHMARK={name}", f"SMP={cpus}", "print-asterinas-config"],
        text=True,
    ).splitlines()
    kind = disk_kind(name)
    return {
        **(disk_settings("kernelet", kind) if kind else {}),
        "vcpus": cpus, "memory_mib": int(grant),
        "outer_cpu": cpu, "outer_machine": machine, "outer_vcpus": int(outer_cpus),
        "outer_memory_mib": int(memory[:-1]) * 1024 if memory.endswith("G") else int(memory.removesuffix("M")),
    }


# The standalone comparators give their guest this disk as its first VirtIO block
# device. Keep the options in step with test/initramfs/src/benchmark/bench_linux_and_aster.sh.
TEST_DISK_DEVICE = (
    "virtio-blk-pci,bus=pcie.0,addr=0x6,drive=x0,serial=vext2,disable-legacy=on,"
    "disable-modern=off,queue-size=64,num-queues=1,request-merging=off,backend_defaults=off,"
    "discard=off,write-zeroes=off,event_idx=off,indirect_desc=off,queue_reset=off"
)


# The comparators use truncate -s 2G in test/initramfs/Makefile ($(EXT2_IMAGE)).
TEST_DISK_SIZE_BYTES = 2 << 30


def make_test_disk(image):
    """Formats the ext2 volume that the guest's init script mounts at /ext2.

    The disabled features are those of the comparators' disk
    (prepare_fs in test/initramfs/src/benchmark/common/prepare_host.sh).
    """
    with image.open("wb") as file:
        file.truncate(TEST_DISK_SIZE_BYTES)
    subprocess.run(
        ["mke2fs", "-q", "-F", "-t", "ext2", "-b", "4096", "-I", "256", "-i", "16384",
         "-m", "5", "-O", "^ext_attr,^resize_inode,^dir_index", image],
        check=True, stdout=subprocess.DEVNULL,
    )


@contextmanager
def test_disk(run):
    """Creates a fresh workload volume and removes it even if setup fails."""
    run.mkdir(parents=True, exist_ok=True)
    disk = run / "ext2.img"
    try:
        make_test_disk(disk)
        yield disk
    finally:
        disk.unlink(missing_ok=True)


def test_disk_qemu_args(disk):
    """Keeps the drive and its device together and escapes QEMU option commas."""
    drive = "if=none,format=raw,id=x0,file=" + str(disk).replace(",", ",,")
    return shlex.join(["-drive", drive, "-device", TEST_DISK_DEVICE])


def validate_make_path(path):
    # Other Make recipes interpolate these paths into double-quoted shell words.
    if any(c in str(path) for c in '$`"\\\n\r'):
        raise ValueError("benchmark paths cannot contain $, backticks, double quotes, backslashes or newlines")


def benchmark_command(name, cpus, run, serial, disk):
    for path in (run, serial, disk):
        validate_make_path(path)
    command = [
        "make", "-s", "-C", str(KERNELET), "asterinas",
        "AUTO_TEST=none", "ASTER_COMMAND=", f"BENCHMARK={name}", f"SMP={cpus}",
        f"ASTER_NATIVE_RUN={run}", f"ASTER_NATIVE_SERIAL={serial}",
    ]
    if disk_kind(name):
        return command + [f"ASTER_DISK_TEMPLATE={disk}", "ASTER_BLOCK=/bench/disk.img",
                          "ASTER_BLOCK_RO=0", "ASTER_RAMDISK_MIB=0", "QEMU_EXTRA="]
    return command + ["ASTER_BLOCK=/dev/vda", f"QEMU_EXTRA={test_disk_qemu_args(disk)}"]


@contextmanager
def benchmark_invocation(name, cpus, run, serial):
    """Stages through safe aliases because Make/cpio paths have their own syntax."""
    run.mkdir(parents=True, exist_ok=True)
    serial.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="kernelet-bench-", dir="/tmp") as directory:
        work = Path(directory)
        (work / "run").symlink_to(run.resolve(), target_is_directory=True)
        (work / "logs").symlink_to(serial.parent.resolve(), target_is_directory=True)
        if name == "vsock/stream":
            for filename in ("serial.log", "host-console.log", "run.json"):
                (run / filename).unlink(missing_ok=True)
            try:
                yield ["env", f"VSOCK_BENCH_RUN={work / 'run'}", "make", "-C", KERNELET,
                       "typedio-vsock-bench", f"BENCHMARK={name}", f"SMP={cpus}"]
            finally:
                if run != serial.parent:
                    for filename in ("serial.log", "host-console.log"):
                        if (run / filename).exists():
                            shutil.copyfile(run / filename, serial.parent / filename)
            return
        if kind := disk_kind(name):
            yield benchmark_command(name, cpus, work / "run", work / "logs" / serial.name, disk_template(kind))
            return
        with test_disk(work / "run") as disk:
            yield benchmark_command(name, cpus, work / "run", work / "logs" / serial.name, disk)


def typedio_vsock_settings(run):
    """Read the grants and transport options used by the integration fixture."""
    config = json.loads((run / "run.json").read_text())
    return {
        "memory_mib": config["guest_memory_mib"],
        "initial_memory_mib": config["guest_memory_initial_mib"],
        "outer_vcpus": config["guest_vcpus"] + 1,
        **{key: value for key, value in config["typedio"].items() if key.startswith("vsock_")},
    }


def virtio_vsock_command(system, cpus):
    """Run a standalone guest and its native AF_VSOCK peers."""
    if system not in ("asterinas", "linux"):
        raise ValueError(f"No Vsock controller for {system}")
    cpu = benchmark_settings("vsock/stream", cpus)["outer_cpu"]
    return ["env", f"GUEST={system}", f"SMP={cpus}", "MEM=8G", f"BENCHMARK_QEMU_CPU={cpu}",
            KERNELET / "endovisor/userspace/bench-virtio-vsock.sh"], {
        "vcpus": cpus, "memory_mib": 8192, "qemu_cpu": cpu,
    }


def run_benchmark(name, directory, run, system="kernelet"):
    import yaml

    files = sorted(directory.glob("bench_result.yaml")) or sorted(
        (directory / "bench_results").glob("*.yaml")
    )
    if not files:
        raise ValueError(f"missing metric definitions for {name}")
    specs = {file.stem: yaml.safe_load(file.read_text()) for file in files}
    cpus = max(spec.get("runtime_config", {}).get("smp", 1) for spec in specs.values())
    serial = run / "serial.log"
    digest = run / "archive.sha256"
    digest.unlink(missing_ok=True)
    serial.unlink(missing_ok=True)
    if name == "vsock/stream" and system != "kernelet":
        command, settings = virtio_vsock_command(system, cpus)
        with serial.open("w") as log:
            rc = subprocess.run(["timeout", "-k", "15", "1800", *command],
                                stdout=log, stderr=subprocess.STDOUT).returncode
    else:
        settings = benchmark_settings(name, cpus)
        with benchmark_invocation(name, cpus, run, serial) as command:
            with (run / "run.log").open("w") as log:
                rc = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT).returncode
        if name == "vsock/stream" and not rc:
            settings.update(typedio_vsock_settings(run))
            serial = run / "run.log"
    record = {"status": "failed", **settings}
    if digest.exists():
        words = digest.read_text().split()
        if words and re.fullmatch("[a-f0-9]{64}", words[0]):
            record["archive_sha256"] = words[0]
    if rc:
        record["exit_code"] = rc
    else:
        try:
            record["metrics"] = measurements(specs, serial)
            record["status"] = "passed"
        except (IndexError, ValueError, OSError) as error:
            record["error"] = str(error)
    return record


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path, help="results directory for this pass")
    parser.add_argument("case", nargs="*", help="specific group/case names to (re)run")
    parser.add_argument("--list", action="store_true", help="show eligible and skipped workloads")
    args = parser.parse_args()
    import yaml

    cases = {
        str(file.parent.relative_to(BENCHMARKS)): file.parent
        for file in sorted(BENCHMARKS.glob("*/*/run.sh"))
    }
    skipped = {
        name: reason
        for reason, names in yaml.safe_load(BLOCKLIST.read_text()).items()
        for name in names
    }
    unknown = (set(args.case) | set(skipped)) - cases.keys()
    if unknown:
        parser.error(f"unknown benchmarks: {sorted(unknown)}")
    if len(set(args.case)) != len(args.case):
        parser.error("a workload may appear only once per invocation")
    selection = args.case or cases
    if args.list:
        for name in selection:
            print(name, skipped.get(name, "eligible"), sep="\t")
        return 0

    revision = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=KERNELET, text=True
    ).strip()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    counts = Counter()
    with (output / ".inventory.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        for prior in output.glob("*/*/result.json"):
            if json.loads(prior.read_text())["revision"] != revision:
                parser.error(f"{prior} comes from another revision; use a fresh output directory")
        for name in selection:
            run = output / name
            run.mkdir(parents=True, exist_ok=True)
            result = run / "result.json"
            if result.exists() and not args.case:
                counts[json.loads(result.read_text())["status"]] += 1
                continue
            # An interrupted retry must resume with this workload still outstanding.
            result.unlink(missing_ok=True)
            record = {"workload": name, "revision": revision}
            if name in skipped:
                record.update(status="skipped", reason=skipped[name])
            else:
                record.update(run_benchmark(name, cases[name], run))
            temp = result.with_suffix(".tmp")
            temp.write_text(json.dumps(record, indent=2) + "\n")
            temp.replace(result)
            print(name, record["status"], flush=True)
            counts[record["status"]] += 1
    print(f"{counts['passed']} passed, {counts['failed']} failed, {counts['skipped']} skipped")
    return int(bool(counts["failed"]))


if __name__ == "__main__":
    raise SystemExit(main())
