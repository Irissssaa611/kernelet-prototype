#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
if [ "${1:-}" = "--help" ]; then
    echo 'Usage: run.sh; run both directions for five message sizes and 5000 round trips against host listeners on ports 9000..9010'
    exit 0
fi
set -eu
port=9000
for mode in source sink; do
    for size in 4096 16384 65536 262144 1048576; do
        /benchmark/bin/vsock_bench "$mode" connect 2 "$port" --size "$size" --bytes 268435456 --fast
        port=$((port + 1))
    done
done
/benchmark/bin/vsock_bench roundtrip connect 2 9010 --size 64 --bytes 320000 --fast
echo 'VIRTIO-VSOCK-BENCH: PASS guest ALL'
