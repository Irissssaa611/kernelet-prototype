#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Build a static dashboard from durable run records (no Actions API at page load)."""
import argparse
import hashlib
import json
import math
import shutil
from collections import defaultdict
from pathlib import Path
from statistics import geometric_mean
from urllib.parse import quote

from systems import SYSTEMS

ASSETS = Path(__file__).with_name("site")

# Scheduling and accept-queue overflow dominate this benchmark's results.
# Asterinas also excludes it from its benchmark overview (asterinas#1782).
HIDDEN_WORKLOAD = "lmbench/tcp_loopback_connect_lat"
HIDDEN_SUITES = {"boot", "hackbench", "schbench", "sysbench"}


def branch_path(branch):
    """Encode a branch as one URL segment without colliding with dashboard files."""
    if not isinstance(branch, str) or not branch:
        raise ValueError("Expected a nonempty branch name")
    name = quote(branch, safe="").replace("~", "~7E").replace("%", "~")
    reserved = {path.name for path in ASSETS.iterdir()} | {"index.json", "runs", "workloads"}
    if name in reserved or name.startswith("."):
        name = f"~{ord(name[0]):02X}" + name[1:]
    return name


def fingerprint(*parts):
    return hashlib.sha256(json.dumps(parts, sort_keys=True).encode()).hexdigest()[:20]


def write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, ensure_ascii=False, allow_nan=False) + "\n")


def build(history, site):
    branches = defaultdict(list, {"main": []})
    for path in sorted((history / "runs").glob("*.json")):
        run = json.loads(path.read_text())
        if str(run["id"]) != path.stem or run["schema"] != 1:
            raise ValueError(f"Invalid run record: {path}")
        branch_path(run["branch"])
        for workloads in (run["workloads"], run.get("inventory", {})):
            for name in tuple(workloads):
                if name == HIDDEN_WORKLOAD or name.partition("/")[0] in HIDDEN_SUITES:
                    del workloads[name]
        branches[run["branch"]].append(run)

    # Drop generated files from earlier builds, including the old mixed history.
    if site.exists():
        shutil.rmtree(site)
    build_branch("main", branches.get("main", []), site)
    for branch, records in sorted(branches.items()):
        build_branch(branch, records, site / branch_path(branch))


def valid_sample(point):
    value = point.get("value")
    return (point["status"] in ("ok", "partial") and type(value) in (int, float)
            and value > 0 and math.isfinite(value))


# These LMbench scripts use files on /ext2 even though their names omit the filesystem.
EXT2_FILE_WORKLOADS = {
    "lmbench/mem_mmap_bw",
    "lmbench/mem_mmap_lat",
    "lmbench/mem_pagefault_lat",
    "lmbench/signal_prot_lat",
    "lmbench/vfs_read_pagecache_bw",
}


def suite_systems(suite):
    # Vsock and fio compare the VM transports and block devices.
    return ("kernelet", "asterinas", "linux") if suite in ("vsock", "fio", "fio-ext2", "fio-raw") else SYSTEMS


def suite_score(metrics, participants=SYSTEMS):
    """Give each workload equal weight, using only metrics shared by all systems."""
    workloads = defaultdict(list)
    included = {}
    for name, metric, higher, row in metrics:
        if not all(valid_sample(row[key]) for key in participants):
            continue
        linux = row["linux"]["value"]
        ratios = {key: row[key]["value"] / linux if higher else linux / row[key]["value"]
                  for key in participants}
        if not all(score > 0 and math.isfinite(score) for score in ratios.values()):
            continue
        workloads[name].append(ratios)
        # A change in coverage or settings must not look like a speedup.
        included.setdefault(name, {})[metric] = [higher, [row[key]["cohort"] for key in participants]]

    scores = dict.fromkeys(SYSTEMS)
    for key in participants:
        means = [geometric_mean(row[key] for row in group) for group in workloads.values()]
        scores[key] = geometric_mean(means) if means else None
    return {
        "scores": scores, "participants": participants, "workloadCount": len(workloads),
        "shared": sum(map(len, workloads.values())), "metricCount": len(metrics),
        "cohort": fingerprint(included),
    }


def build_branch(branch, records, site):
    shutil.copytree(ASSETS, site)
    runs = []
    timelines = defaultdict(dict)
    catalog = {}
    for run in records:
        for system in set(run.get("systems", ())) - set(SYSTEMS):
            run["environment"].pop(system, None)
        run["systems"] = SYSTEMS
        for job in run["workloads"].values():
            job["systems"] = {key: job["systems"][key] for key in SYSTEMS if key in job["systems"]}
        run_id = str(run["id"])
        runs.append({key: run[key] for key in ("id", "attempt", "time", "sha", "trigger", "branch", "repository")})
        machine = run.get("machine", {})
        measured = expected = 0
        for name, job in run["workloads"].items():
            for key in suite_systems(name.partition("/")[0]):
                expected += len(job["metrics"])
                result = job["systems"].get(key, {})
                measured += sum("value" in point for point in result.get("metrics", {}).values())
        runs[-1].update(measured=measured, expected=expected,
                        arch=run["environment"].get("arch"), cpu=run["environment"].get("cpu"),
                        boot=machine.get("boot_id_sha256"), kernel=machine.get("kernel"))
        write(site / "runs" / f"{run_id}.json", run)
        suites = defaultdict(list)
        env = run["environment"]
        for name, job in run["workloads"].items():
            file = fingerprint(name) + ".json"
            for metric, definition in job["metrics"].items():
                row = {}
                for system in SYSTEMS:
                    result = job["systems"].get(system, {})
                    point = result.get("metrics", {}).get(metric, {})
                    profile = {k: env.get(k) for k in ("arch","cpu","affinity","host_kernel","runner","qemu","qemu_cpu","threads_per_core","image")}
                    profile["machine"] = {k: machine.get(k) for k in
                                          ("cpuinfo", "topology", "memory_kib", "machine_model", "runner_image_version")}
                    if system == "gvisor":
                        profile.update(platform=env.get("platform"), runsc=env.get("runsc"))
                    if system == "linux":
                        profile["kernel"] = env.get("linux_sha256")
                    row[system] = {**point, "unit": definition["unit"],
                                   "cohort": fingerprint(profile, definition["definition"], job["input"], result.get("settings")),
                                   "status": result.get("status", "unavailable")}
                    if "settings" in result:
                        row[system]["settings"] = result["settings"]
                        row[system]["runtime"] = (env.get("platform") if system == "gvisor" else "QEMU/KVM")
                    if point.get("value") is None:
                        row[system]["reason"] = point.get("reason") or result.get("reason") or run.get("interruption") or "Measurement did not complete"
                suites[name.partition("/")[0]].append((name, metric, definition["higher"], row))
                timelines[file].setdefault(metric, {})[run_id] = row
                item = catalog.setdefault(name, {"file": file, "metrics": {}})
                prior = item["metrics"].get(metric)
                if prior is None or prior["time"] < run["time"]:
                    item["metrics"][metric] = {**definition, "time": run["time"]}
        # Keep the SQLite group ID stable for existing trend links.
        for suite, other, prefix in (
            ("lmbench", "lmbench-no-ext2", None),
            ("sqlite", "sqlite-no-ext2", "sqlite/ramfs_"),
            ("fio", "fio-raw", "fio/raw_"),
        ):
            if suite not in suites:
                continue
            # Older runs may have samples for only one filesystem group.
            suites[f"{suite}-ext2"] = []
            suites[other] = []
            for item in suites[suite]:
                name = item[0]
                if name.startswith(f"{suite}/ext2_") or name in EXT2_FILE_WORKLOADS:
                    group = f"{suite}-ext2"
                elif prefix is None or name.startswith(prefix):
                    group = other
                else:
                    continue
                suites[group].append(item)
                catalog[name]["group"] = group
        runs[-1]["suites"] = {name: suite_score(metrics, suite_systems(name)) for name, metrics in suites.items()}
    for file, series in timelines.items():
        write(site / "workloads" / file, series)
    write(site / "index.json", {"branch": branch, "runs": sorted(runs, key=lambda r: (r["time"], r["id"])), "workloads": catalog})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("history", type=Path)
    parser.add_argument("site", type=Path)
    args = parser.parse_args()
    build(args.history, args.site)
