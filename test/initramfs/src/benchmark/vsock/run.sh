#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
if [ "${1:-}" = "--help" ]; then
    echo 'Usage: run.sh [vsock_bench arguments]; default: source connect 2 9000 --size 65536 --bytes 268435456 --fast'
    exit 0
fi
set -eu
if [ "$#" -eq 0 ]; then
    set -- source connect 2 9000 --size 65536 --bytes 268435456 --fast
fi
exec /benchmark/bin/vsock_bench "$@"
