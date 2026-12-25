#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Run or resume one pass through the native Asterinas benchmark inventory."""

import argparse
import fcntl
import json
import math
import re
import subprocess
from collections import Counter
from functools import cache
from pathlib import Path



KERNELET = Path(__file__).resolve().parents[2]
BENCHMARKS = KERNELET.parent / "test/initramfs/src/benchmark"
BLOCKLIST = KERNELET / "test/benchmark/benchmark-blocklist.yaml"
NUMBER = re.compile(r"[+-]?(?:\d+(?:\.\d*)?|\.\d+)(?:[Ee][+-]?\d+)?")


def fio_measurement(rule, serial):
    """Reads one successful single-job FIO result as decimal MB/s.

    This applies the checks of test/initramfs/src/benchmark/fio/common/parse_result.sh.
    """
    direction = rule["direction"]
    if direction not in ("read", "write"):
        raise ValueError(f"invalid FIO result direction {direction!r}")
    lines = [line.rstrip("\r") for line in serial.splitlines()]
    if lines.count("FIO_RESULT_BEGIN") != 1 or lines.count("FIO_RESULT_END") != 1:
        raise ValueError("expected exactly one complete FIO result block")
    begin, end = lines.index("FIO_RESULT_BEGIN"), lines.index("FIO_RESULT_END")
    # The enclosing Linux kernel can print its own lines inside the block.
    block = [line for line in lines[begin + 1:end] if not line.startswith("kernelet:")]
    try:
        report = json.loads("\n".join(block))
    except json.JSONDecodeError as error:
        raise ValueError(f"invalid FIO result block: {error}") from error
    jobs = report.get("jobs")
    if not isinstance(jobs, list) or len(jobs) != 1:
        raise ValueError("expected exactly one FIO job")
    job = jobs[0]
    if job.get("error") != 0:
        raise ValueError("FIO job failed")
    configured = job.get("job options", {}).get("rw", report.get("global options", {}).get("rw"))
    if configured != direction:
        raise ValueError("FIO job direction does not match the result configuration")
    rate = job.get(direction, {}).get("bw_bytes")
    if isinstance(rate, bool) or not isinstance(rate, (int, float)) or not math.isfinite(rate) or rate <= 0:
        raise ValueError("FIO bandwidth must be a positive finite number")
    return rate / 1000000, f"{direction} bw_bytes={rate}"


def measurement(spec, serial):
    if spec["result_extraction"].get("parser") == "fio_json":
        return fio_measurement(spec["result_extraction"], serial)
    # lmdd and its shell label write separately. The enclosing Linux kernel
    # can print shutdown messages between the label and the guest's result.
    serial = re.sub(r"(?m)^((?:lmdd result|Simple syscall): )(?:kernelet:[^\n]*\n)+(?=[0-9])", r"\1", serial)
    lines = serial.splitlines()
    rule = spec["result_extraction"]
    pattern = re.compile(rule["search_pattern"])
    matches = [line for line in lines if pattern.search(line)]
    occurrence = rule.get("nth_occurrence", 1)
    if len(matches) < occurrence:
        raise ValueError(f"Missing output matching {pattern.pattern}")
    line = matches[occurrence - 1]
    fields = line.split()
    column = rule["result_index"]
    field = fields[-1 if column == "NF" else int(column) - 1]
    unit = spec["chart"]["unit"]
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


def benchmark_settings(name, cpus):
    cpu, machine, outer_cpus, memory, grant = subprocess.check_output(
        ["make", "-s", "--no-print-directory", "-C", KERNELET,
         f"BENCHMARK={name}", f"SMP={cpus}", "print-asterinas-config"],
        text=True,
    ).splitlines()
    return {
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


def make_test_disk(image):
    """Formats the ext2 volume that the guest's init script mounts at /ext2.

    The size and the disabled features are those of the comparators' disk
    (prepare_fs in test/initramfs/src/benchmark/common/prepare_host.sh).
    """
    with image.open("wb") as file:
        file.truncate(2 << 30)
    subprocess.run(
        ["mke2fs", "-q", "-F", "-O", "^ext_attr", "-O", "^resize_inode", "-O", "^dir_index", image],
        check=True, stdout=subprocess.DEVNULL,
    )


def benchmark_command(name, cpus, run, serial, disk):
    # The outer Linux kernel sees the disk as /dev/vda. The holder attaches it
    # as a TypedIO Block device, which the kernelet also names /dev/vda.
    return [
        "make", "-s", "-C", str(KERNELET), "asterinas",
        "AUTO_TEST=none", "ASTER_COMMAND=", f"BENCHMARK={name}", f"SMP={cpus}",
        f"ASTER_NATIVE_RUN={run}", f"ASTER_NATIVE_SERIAL={serial}",
        "ASTER_BLOCK=/dev/vda",
        f"QEMU_EXTRA=-drive if=none,format=raw,id=x0,file={disk} -device {TEST_DISK_DEVICE}",
    ]


def run_benchmark(name, directory, run):
    import yaml

    files = sorted(directory.glob("bench_result.yaml")) or sorted(
        (directory / "bench_results").glob("*.yaml")
    )
    if not files:
        raise ValueError(f"missing metric definitions for {name}")
    specs = {file.stem: yaml.safe_load(file.read_text()) for file in files}
    cpus = max(spec.get("runtime_config", {}).get("smp", 1) for spec in specs.values())
    settings = benchmark_settings(name, cpus)
    serial = run / "serial.log"
    digest = run / "archive.sha256"
    digest.unlink(missing_ok=True)
    serial.unlink(missing_ok=True)
    disk = run / "ext2.img"
    make_test_disk(disk)
    command = benchmark_command(name, cpus, run, serial, disk)
    try:
        with (run / "run.log").open("w") as log:
            rc = subprocess.run(command, stdout=log, stderr=subprocess.STDOUT).returncode
    finally:
        # A workload can fill the volume. Do not keep one per sample.
        disk.unlink(missing_ok=True)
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
