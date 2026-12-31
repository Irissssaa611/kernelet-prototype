#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
if [ "${1:-}" = "--help" ]; then
    echo 'Usage: run.sh; run both directions for five message sizes (8 GiB each) and 200000 round trips against host listeners on ports 9000..9010'
    exit 0
fi
set -eu
matrix=$(/benchmark/bin/vsock_bench --matrix)
[ -n "$matrix" ]
while read -r mode host size bytes port; do
    /benchmark/bin/vsock_bench "$mode" connect 2 "$port" --size "$size" --bytes "$bytes" --fast
done <<EOF
$matrix
EOF
echo 'VIRTIO-VSOCK-BENCH: PASS guest ALL'
