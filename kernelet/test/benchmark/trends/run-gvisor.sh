#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Use the benchmark initramfs from the same checkout as the VM baselines.
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0 WORKLOAD|--probe CPUS MEMORY_MIB [--ext2]" \
        "Run a workload or probe with gVisor. RUNSC_PLATFORM selects the platform." \
        "--ext2 requires KERNELET_DISK_TEMPLATE to point to a gzip-compressed 2 GiB ext2 image."
    exit 0
fi

set -euo pipefail
workload=$1
cpus=$2
memory_mib=$3
bundle=$(mktemp -d)
id="bench-${bundle##*.}"
platform=${RUNSC_PLATFORM:-kvm}
runtime=(runsc --root="$bundle/state" --platform="$platform" --network=none)
cleanup() {
    "${runtime[@]}" delete --force "$id" >/dev/null 2>&1 || true
    # runsc retains its shared loopback network namespace under the runtime root.
    if mountpoint -q "$bundle/state/null-netns"; then
        umount "$bundle/state/null-netns"
    fi
    if mountpoint -q "$bundle/ext2"; then
        umount "$bundle/ext2"
    fi
    if mountpoint -q "$bundle/disk"; then
        umount "$bundle/disk"
    fi
    rm -rf -- "$bundle"
}
trap cleanup EXIT
if [[ $workload == --probe ]]; then
    rootfs="$bundle/rootfs"
    mkdir -p "$rootfs"/{bin,dev,proc,sys,tmp}
    cp "$(kernelet/tools/find-busybox.sh --interactive)" "$rootfs/bin/busybox"
else
    make initramfs "BENCHMARK=$workload" "SMP=$cpus"
    rootfs=$(realpath test/initramfs/build/initramfs)
fi
cd "$bundle"
if [[ ${4:-} == --ext2 ]]; then
    # Match the VM test volume without making the initramfs writable.
    mkdir ext2 disk
    mount -t tmpfs -o size=2304m,noswap tmpfs disk
    gzip -dc "${KERNELET_DISK_TEMPLATE:?}" > disk/ext2.img
    [[ $(stat -c %s disk/ext2.img) == 2147483648 ]]
    mount -t ext2 -o loop,nodev,nosuid disk/ext2.img ext2
fi
runsc spec
python3 - "$workload" "$cpus" "$memory_mib" "$rootfs" <<'PY'
import json
import os
import sys
from pathlib import Path

name, count, memory, root = sys.argv[1:]
spec = json.loads(Path("config.json").read_text())
allowed = sorted(os.sched_getaffinity(0))
if len(allowed) < int(count):
    sys.exit("Insufficient runner CPUs for the workload")
spec["root"] = {"path": root, "readonly": True}
command = ["/bin/busybox", "echo", "gVisor sandbox started"] if name == "--probe" else [
    "/bin/taskset", format((1 << int(count)) - 1, "x"), "/bin/sh", f"/benchmark/{name}/run.sh"
]
spec["process"].update(args=command, cwd="/tmp", terminal=False)
spec["linux"]["resources"] = {"cpu": {"cpus": ",".join(map(str, allowed))},
                              "memory": {"limit": int(memory) * 1024**2}}
spec["mounts"].append({"destination": "/tmp", "type": "tmpfs", "source": "tmpfs",
                       "options": ["rw", "mode=1777", f"size={memory}m"]})
if Path("ext2").is_mount():
    spec["mounts"].append({"destination": "/ext2", "type": "bind", "source": str(Path("ext2").resolve()),
                           "options": ["bind", "rw"]})
Path("config.json").write_text(json.dumps(spec))
PY
"${runtime[@]}" run --bundle "$bundle" "$id"
