#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Build a static dashboard from durable run records (no Actions API at page load)."""
import argparse
import hashlib
import json
import shutil
from collections import defaultdict
from pathlib import Path

from systems import SYSTEMS


def fingerprint(*parts):
    return hashlib.sha256(json.dumps(parts, sort_keys=True).encode()).hexdigest()[:20]


def write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, ensure_ascii=False, allow_nan=False) + "\n")


def build(history, site):
    shutil.copytree(Path(__file__).with_name("site"), site, dirs_exist_ok=True)
    runs = []
    timelines = defaultdict(dict)
    catalog = {}
    for path in sorted((history / "runs").glob("*.json")):
        run = json.loads(path.read_text())
        if str(run["id"]) != path.stem or run["schema"] != 1:
            raise ValueError(f"Invalid run record: {path}")
        for system in set(run.get("systems", ())) - set(SYSTEMS):
            run["environment"].pop(system, None)
        run["systems"] = SYSTEMS
        for job in run["workloads"].values():
            job["systems"] = {key: job["systems"][key] for key in SYSTEMS if key in job["systems"]}
        run_id = path.stem
        runs.append({key: run[key] for key in ("id", "attempt", "time", "sha", "trigger", "branch", "repository")})
        machine = run.get("machine", {})
        measured = sum("value" in metric for job in run["workloads"].values()
                       for result in job["systems"].values() for metric in result.get("metrics", {}).values())
        runs[-1].update(measured=measured, expected=sum(len(job["metrics"]) * len(SYSTEMS) for job in run["workloads"].values()),
                        arch=run["environment"].get("arch"), cpu=run["environment"].get("cpu"),
                        boot=machine.get("boot_id_sha256"), kernel=machine.get("kernel"))
        write(site / "runs" / path.name, run)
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
                timelines[file].setdefault(metric, {})[run_id] = row
                item = catalog.setdefault(name, {"file": file, "metrics": {}})
                prior = item["metrics"].get(metric)
                if prior is None or prior["time"] < run["time"]:
                    item["metrics"][metric] = {**definition, "time": run["time"]}
    for file, series in timelines.items():
        write(site / "workloads" / file, series)
    write(site / "index.json", {"runs": sorted(runs, key=lambda r: (r["time"], r["id"])), "workloads": catalog})


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("history", type=Path)
    parser.add_argument("site", type=Path)
    args = parser.parse_args()
    build(args.history, args.site)
