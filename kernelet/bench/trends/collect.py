#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Plan or collect one observation per eligible workload, system and metric."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import runpy
import shutil
import subprocess
import sys
import tempfile
from datetime import datetime, timezone

import yaml

import machine

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
TOOLS = ROOT / "kernelet/tools"
NATIVE = runpy.run_path(str(TOOLS / "run-asterinas-benchmarks.py"))
BENCH = NATIVE["BENCHMARKS"]
SYSTEMS = ("kernelet", "asterinas", "linux", "gvisor", "pvm")
PVM_IMAGES = ROOT / "kernelet/.build/benchmark-pvm"


def save(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(mode="w", dir=path.parent, delete=False) as f:
        json.dump(value, f, ensure_ascii=False, allow_nan=False)
        f.write("\n")
    os.replace(f.name, path)


def output(*args):
    return subprocess.check_output(args, cwd=ROOT, text=True).strip()


def digest(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def specs(name):
    base = BENCH / name
    paths = sorted(base.glob("bench_result.yaml")) or sorted((base / "bench_results").glob("*.yaml"))
    if not paths:
        raise ValueError(f"No metric definitions for {name}")
    return {p.stem: yaml.safe_load(p.read_text()) for p in paths}


def plan(destination, selection):
    inventory = dict(line.split("\t", 1) for line in output(
        sys.executable, str(TOOLS / "run-asterinas-benchmarks.py"), "--list", str(destination)
    ).splitlines())
    names = [name for name, reason in inventory.items() if reason == "eligible"]
    if set(selection) - set(names):
        raise ValueError("Requested workload is absent from the eligible inventory")
    # Collect the dashboard's default metric first in case the job is interrupted.
    names.sort(key=lambda name: (name != "lmbench/process_getppid_lat", name))
    sources = ROOT / "test/initramfs/nix/benchmark"
    common_inputs = b"".join(p.read_bytes() for p in sorted(sources.glob("*.nix")))
    host = machine.capture()
    jobs = {}
    for name in selection or names:
        definitions = specs(name)
        vcpus = max(s.get("runtime_config", {}).get("smp", 1) for s in definitions.values())
        budget = max(2, vcpus)
        cpus = host["core_cpus"][:budget]
        unsupported = {}
        if len(cpus) < budget:
            reason = f"Needs {budget} distinct host cores, runner offers {len(cpus)}."
            unsupported = {system: {"status": "unsupported", "reason": reason} for system in SYSTEMS}
            cpus = []
        jobs[name] = {"metrics": {
            key: {"title": spec["chart"]["title"], "unit": spec["chart"]["unit"],
                  "higher": spec["alert"]["bigger_is_better"],
                  "definition": hashlib.sha256(json.dumps(spec, sort_keys=True).encode()).hexdigest()}
            for key, spec in definitions.items()},
            "input": hashlib.sha256(common_inputs + (BENCH / name / "run.sh").read_bytes()).hexdigest(), "host_cpus": cpus, "systems": unsupported}
    started = datetime.now(timezone.utc)
    record = {"schema": 1, "id": os.getenv("GITHUB_RUN_ID", started.strftime("%Y%m%d%H%M%S")),
              "attempt": int(os.getenv("GITHUB_RUN_ATTEMPT", "1")), "time": started.isoformat(),
              "sha": output("git", "rev-parse", "HEAD"), "branch": os.getenv("GITHUB_REF_NAME", output("git", "branch", "--show-current")),
              "repository": os.getenv("GITHUB_REPOSITORY", "asterinas/kernelet-prototype"),
              "trigger": os.getenv("GITHUB_EVENT_NAME", "local"), "inventory": inventory,
              "machine": host, "environment": {}, "systems": SYSTEMS, "workloads": jobs}
    save(destination, record)


def pvm_build():
    manifest = PVM_IMAGES / "hashes"
    if not manifest.exists():
        return None
    hashes = {}
    for line in manifest.read_text().splitlines():
        checksum, name = line.split()
        hashes[name] = checksum
    return {"revision": (PVM_IMAGES / "revision").read_text().strip(), "sha256": hashes}


def environment():
    cpu = dict(line.split(":", 1) for line in output("lscpu").splitlines() if ":" in line)
    runsc = shutil.which("runsc")
    return {"arch": platform.machine(), "cpu": cpu["Model name"].strip(), "host_kernel": platform.release(),
            "affinity": sorted(os.sched_getaffinity(0)), "runner": os.getenv("RUNNER_PROFILE", "local"),
            "image": os.getenv("BENCH_IMAGE_ID"), "toolchain": output("rustc", "--version"),
            "host_memory_mib": int(Path("/proc/meminfo").read_text().splitlines()[0].split()[1]) // 1024,
            "threads_per_core": cpu.get("Thread(s) per core", "").strip(), "qemu": output("qemu-system-x86_64", "--version").splitlines()[0],
            "qemu_cpu": output("make", "-s", "--no-print-directory", "-C", "kernelet", "print-qemu-cpu"),
            "runsc": output(runsc, "--version").splitlines()[0] if runsc else None,
            "pvm": pvm_build(),
            "platform": os.getenv("RUNSC_PLATFORM", "kvm"),
            "linux_sha256": digest(Path("/opt/linux_binary_cache/vmlinuz")) if Path("/opt/linux_binary_cache/vmlinuz").exists() else None}


def values(name, definitions, log, system=None):
    text = log.read_text(errors="replace")
    if system == "pvm":
        text = text.partition("\nPVM-GUEST-READY\n")[2].partition(f"\nPVM-WORKLOAD-DONE {name}\n")[0]
    metrics = {}
    for key, spec in definitions.items():
        try:
            if key == "p50_rps" and re.search(r"RPS percentiles[^\n]*\(0 total samples\)", text):
                raise ValueError("Empty RPS histogram")
            value, line = NATIVE["measurement"](spec, text)
            metrics[key] = {"value": value, "output": line[:512]}
        except (IndexError, KeyError, ValueError) as e:
            metrics[key] = {"reason": str(e) or "Missing metric output"}
    return metrics


def measure(system, name, definitions, scratch, logs, host_cpus):
    config = next((s["runtime_config"] for s in definitions.values() if s.get("runtime_config")), {})
    cpus = config.get("smp", 1)
    memory = str(config.get("mem", "8G"))
    mib = int(memory[:-1]) * (1024 if memory.endswith("G") else 1)
    log = logs / system / name / "run.log"
    log.parent.mkdir(parents=True, exist_ok=True)
    serial = log
    settings = {"vcpus": cpus, "memory_mib": mib, "host_cpus": host_cpus}
    if system == "gvisor" and name.startswith("boot/"):
        return {"status": "unsupported", "reason": "Guest uptime has no equivalent start event in runsc."}
    if system in ("kernelet", "pvm"):
        grant = NATIVE["COPY_GRANT_MIB"].get(name, NATIVE["DEFAULT_GRANT_MIB"])
        settings.update(memory_mib=grant, outer_memory_mib=4096, outer_vcpus=max(cpus, 2))
    if system == "kernelet":
        serial = log.with_name("serial.log")
        serial.unlink(missing_ok=True)
        cmd = ["make", "-s", "-C", "kernelet", "asterinas-native", "AUTO_TEST=none", "ASTER_COMMAND=",
               f"BENCHMARK={name}", f"SMP={cpus}", f"ASTER_MEMORY_MIB={grant}", "ASTER_HOST_MEMORY=4G",
               f"ASTER_NATIVE_RUN={scratch}", f"ASTER_NATIVE_SERIAL={serial}"]
    elif system == "pvm":
        settings.update(working_directory="/tmp", tmpfs_size="100%")
        if os.getenv("PVM_PROBE_OUTCOME", "success") != "success" or not (PVM_IMAGES / "hashes").is_file():
            return {"status": "failed", "settings": settings,
                    "reason": "PVM preparation or verified guest boot failed. See pvm-setup.log."}
        cmd = [HERE / "pvm/run.sh", name, str(cpus), str(grant)]
    elif system == "gvisor":
        if os.getenv("RUNSC_PROBE_OUTCOME") == "failure":
            return {"status": "failed", "settings": settings,
                    "reason": "The gVisor KVM sandbox failed its CI startup probe."}
        settings["working_directory"] = "/tmp"
        if cpus > len(os.sched_getaffinity(0)):
            return {"status": "unsupported", "settings": settings,
                    "reason": f"Requires {cpus} CPUs, more than the runner permits."}
        cmd = [HERE / "run-gvisor.sh", name, str(cpus), str(mib)]
    else:
        cmd = ["bash", BENCH / "bench_linux_and_aster.sh", name, "x86-64", system]
    try:
        with log.open("wb") as transcript:
            mask = ",".join(map(str, host_cpus))
            rc = subprocess.run(["taskset", "-c", mask, "timeout", "-k", "15", "1800", *cmd], cwd=ROOT, stdin=subprocess.DEVNULL,
                                stdout=transcript, stderr=subprocess.STDOUT).returncode
        if rc:
            if rc in (124, 137):
                raise ValueError("Measurement timed out after 30 minutes")
            transcript = log.read_text(errors="replace")
            if system == "pvm":
                if "Initramfs unpacking failed: write error" in transcript and name == "boot/boot_lat_500MB":
                    return {"status": "unsupported", "settings": settings,
                            "reason": f"The {grant} MiB guest could not unpack the 500 MB padded initramfs."}
                missing = re.search(r"^Missing (PVM-[^\n]+)$", transcript, re.M)
                if missing:
                    raise ValueError(f"Missing {missing[1]} in the PVM serial log.")
            if "ComponentSystemInitError" in transcript:
                raise ValueError("Standalone Asterinas could not initialize its kernel components.")
            if "The kernel seems panicked" in transcript:
                raise ValueError("Standalone Asterinas panicked during the benchmark.")
            raise ValueError(f"Runner exited with status {rc}. See the run log artifact.")
        if system in ("linux", "asterinas") and f"Benchmark finished: {name} on {system}" not in log.read_text(errors="replace"):
            raise ValueError("Guest did not report benchmark completion")
        metrics = values(name, definitions, serial, system)
        status = "ok" if all("value" in m for m in metrics.values()) else "partial"
        return {"status": status, "settings": settings, "metrics": metrics}
    except (OSError, ValueError) as e:
        return {"status": "failed", "settings": settings, "reason": str(e)}


def collect(path, logs, group):
    run = json.loads(path.read_text())
    if run["sha"] != output("git", "rev-parse", "HEAD"):
        raise ValueError("Plan and checkout revisions differ")
    host = run["machine"]
    if machine.boot_id(os.getenv("RUNNER_BOOT_ID_FILE", "/proc/sys/kernel/random/boot_id")) != host["boot_id_sha256"]:
        raise ValueError("Checkpoint belongs to a different runner boot")
    if group and set(group) != os.sched_getaffinity(0):
        raise ValueError("Effective container CPU mask differs from the frozen budget")
    env = environment()
    env["affinity"] = host["allowed_cpus"]
    if run["environment"] and run["environment"] != env:
        raise ValueError("Runner environment changed during this collection")
    run["environment"] = env
    save(path, run)
    scratch = logs / "native-build"
    for name, job in run["workloads"].items():
        if group and job["host_cpus"] != group:
            continue
        for system in SYSTEMS:
            if system in job["systems"]:
                continue
            print(name, system, flush=True)
            result = measure(system, name, specs(name), scratch, logs, job["host_cpus"])
            job["systems"][system] = result
            if result["status"] == "ok":
                files = {"kernelet": {"guest": scratch / "stage/asterinas.image",
                                      "endovisor": scratch / "stage/modules/endovisor.ko"},
                         "pvm": {"workload_initramfs": ROOT / "test/initramfs/build/initramfs.cpio.gz"},
                         "asterinas": {"bundle": ROOT / "target/osdk/asterinas/bundle.toml"}}
                for label, file in files.get(system, {}).items():
                    if file.exists():
                        result.setdefault("artifacts", {})[label] = digest(file)
            save(path, run)
            print(result["status"], result.get("reason", ""), flush=True)
    if not any("value" in metric for job in run["workloads"].values()
               for result in job["systems"].values() for metric in result.get("metrics", {}).values()):
        raise SystemExit("No system produced a measurement")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=["plan", "collect"])
    parser.add_argument("record", type=Path)
    parser.add_argument("--host-cpus", help="Measure the frozen group matching this Docker cpuset")
    parser.add_argument("--logs", type=Path, default=ROOT / "kernelet/.build/trend-logs")
    parser.add_argument("--workload", action="append", default=[], help="Select a workload for a local/preview run")
    args = parser.parse_args()
    if args.action == "plan":
        plan(args.record.resolve(), args.workload)
    else:
        group = [int(cpu) for cpu in args.host_cpus.split(",")] if args.host_cpus else None
        collect(args.record.resolve(), args.logs.resolve(), group)
