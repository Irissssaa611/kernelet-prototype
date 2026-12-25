#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
if [[ ${1:-} == --help ]]; then
    echo 'Usage: bench-virtio-vsock.sh; starts native AF_VSOCK peers and make run_kernel VSOCK=on BENCHMARK=vsock/stream. SMP controls guest CPUs.'
    exit 0
fi
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/../../.." && pwd)
cd "$repo"
export CARGO_NET_OFFLINE=true
make -C kernelet/endovisor/userspace
logs="$repo/kernelet/.build/typedio-vsock/virtio-host"
mkdir -p "$logs"
pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    wait || true
}
trap cleanup EXIT
port=9000
for mode in sink source; do
    for size in 4096 16384 65536 262144 1048576; do
        kernelet/.build/vsock-tools/vsock-host-bench "$mode" listen "$port" --size "$size" --bytes 8589934592 --fast >"$logs/$port.log" 2>&1 &
        pids+=("$!")
        port=$((port + 1))
    done
done
kernelet/.build/vsock-tools/vsock-host-bench echo listen 9010 --size 64 --fast >"$logs/9010.log" 2>&1 &
pids+=("$!")
# Wait for explicit listener readiness before booting the native guest.
for port in {9000..9010}; do
    for attempt in {1..100}; do
        if grep -q 'READY vsock-bench' "$logs/$port.log"; then break; fi
        if grep -q 'FAIL' "$logs/$port.log"; then cat "$logs/$port.log"; exit 1; fi
        sleep 0.05
    done
    grep -q 'READY vsock-bench' "$logs/$port.log"
done
make run_kernel VSOCK=on BENCHMARK=vsock/stream AUTO_TEST=none SMP="${SMP:-1}"
for pid in "${pids[@]}"; do wait "$pid"; done
pids=()
cat "$logs"/*.log
echo 'VIRTIO-VSOCK-BENCH: PASS host ALL'
