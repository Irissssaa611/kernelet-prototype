# SPDX-License-Identifier: MPL-2.0
"""Capture the runner itself before entering a measurement container."""
import hashlib
import json
import os
import platform
from pathlib import Path
import subprocess


def read(path):
    try:
        return Path(path).read_text().strip()
    except (FileNotFoundError, PermissionError):
        return None


def boot_id(path="/proc/sys/kernel/random/boot_id"):
    # Publish a comparison key rather than a raw system UUID or hostname.
    return hashlib.sha256(Path(path).read_bytes().strip()).hexdigest()


def capture():
    allowed = sorted(os.sched_getaffinity(0))
    cores = {}
    topology = []
    for cpu in allowed:
        base = Path(f"/sys/devices/system/cpu/cpu{cpu}")
        socket = int((base / "topology/physical_package_id").read_text())
        core = int((base / "topology/core_id").read_text())
        cores.setdefault((socket, core), cpu)
        topology.append({"cpu": cpu, "socket": socket, "core": core,
                         "siblings": read(base / "topology/thread_siblings_list"),
                         "numa": next((p.name for p in base.glob("node[0-9]*")), None),
                         "governor": read(base / "cpufreq/scaling_governor")})
    info = dict(line.split(":", 1) for line in Path("/proc/cpuinfo").read_text().split("\n\n")[0].splitlines() if ":" in line)
    fields = {k.strip(): v.strip() for k, v in info.items()}
    memory = dict(line.split(":", 1) for line in Path("/proc/meminfo").read_text().splitlines())
    disks = subprocess.check_output(["lsblk", "--json", "--bytes", "--nodeps", "-o",
                                     "TYPE,SIZE,MODEL,ROTA"], text=True)
    return {"boot_id_sha256": boot_id(), "arch": platform.machine(), "kernel": platform.release(),
            "os": platform.freedesktop_os_release().get("PRETTY_NAME"),
            "runner": os.getenv("RUNNER_PROFILE", "local"),
            "runner_image": os.getenv("ImageOS"), "runner_image_version": os.getenv("ImageVersion"),
            "vendor": read("/sys/class/dmi/id/sys_vendor"), "machine_model": read("/sys/class/dmi/id/product_name"),
            "cpuinfo": {k: fields.get(k) for k in ("vendor_id", "model name", "cpu family", "model", "stepping",
                                                   "microcode", "cache size", "flags", "address sizes")},
            "allowed_cpus": allowed, "topology": topology,
            "core_cpus": [cores[key] for key in sorted(cores)],
            "memory_kib": int(memory["MemTotal"].split()[0]), "swap_kib": int(memory["SwapTotal"].split()[0]),
            "disks": [d for d in json.loads(disks)["blockdevices"] if d["type"] == "disk"]}


if __name__ == "__main__":
    import argparse

    argparse.ArgumentParser(description=__doc__).parse_args()
