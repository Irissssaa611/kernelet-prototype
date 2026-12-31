#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
# Emit a marked, fully populated image. Sparse holes inflate read throughput.
set -eu
if [ "${1:-}" = --help ]; then
    echo "Usage: $0 > DISPOSABLE_IMAGE"
    exit 0
fi
printf 'fio-raw-scratch-v1\n' | dd bs=1M count=1 conv=sync status=none
dd if=/dev/zero bs=1M count=1024 status=none
