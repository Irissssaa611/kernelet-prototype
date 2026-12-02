#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Use the benchmark initramfs from the same checkout as the VM baselines.
set -euo pipefail
workload=$1
cpus=$2
memory_mib=$3
bundle=$(mktemp -d)
id="bench-${bundle##*.}"
platform=${RUNSC_PLATFORM:-systrap}
runtime=(runsc --root="$bundle/state" --platform="$platform" --network=none)
cleanup() {
    "${runtime[@]}" delete --force "$id" >/dev/null 2>&1 || true
    # runsc retains its shared loopback network namespace under the runtime root.
    if mountpoint -q "$bundle/state/null-netns"; then
        umount "$bundle/state/null-netns"
    fi
    rm -rf -- "$bundle"
}
trap cleanup EXIT
make initramfs "BENCHMARK=$workload" "SMP=$cpus"
rootfs=$(realpath test/initramfs/build/initramfs)
cd "$bundle"
runsc spec
python3 - "$workload" "$cpus" "$memory_mib" "$rootfs" <<'PY'
import json
import os
import sys
from pathlib import Path

name, count, memory, root = sys.argv[1:]
spec = json.loads(Path("config.json").read_text())
allowed = sorted(os.sched_getaffinity(0))[:int(count)]
if len(allowed) != int(count):
    sys.exit("Insufficient runner CPUs for the workload")
spec["root"] = {"path": root, "readonly": True}
spec["process"].update(args=["/bin/sh", f"/benchmark/{name}/run.sh"], cwd="/tmp", terminal=False)
spec["linux"]["resources"] = {"cpu": {"cpus": ",".join(map(str, allowed))},
                              "memory": {"limit": int(memory) * 1024**2}}
spec["mounts"].append({"destination": "/tmp", "type": "tmpfs", "source": "tmpfs",
                       "options": ["rw", "mode=1777", f"size={memory}m"]})
Path("config.json").write_text(json.dumps(spec))
PY
"${runtime[@]}" run --bundle "$bundle" "$id"
