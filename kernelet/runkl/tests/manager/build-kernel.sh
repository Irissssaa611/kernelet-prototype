#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
# Build the patched host and its matching endovisor module for manager tests.

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Build the patched Linux kernel and matching module in RUNKL_MANAGER_BUILD."
    exit 0
fi

set -eu

cd "$(dirname "$0")/../../.."
here=$(pwd)
out=${RUNKL_MANAGER_BUILD:-$here/.build/runkl-manager}
mkdir -p "$out"

exec 9>"$out/kernel-build.lock"
flock 9

exec python3 runkl/tests/manager/build-kernel.py --work "$out"
