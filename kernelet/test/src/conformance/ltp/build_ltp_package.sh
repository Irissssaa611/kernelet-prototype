#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0 TARGET_DIR" \
        "Stage the shared LTP package and Kernelet block-device exclusions in TARGET_DIR."
    exit 0
fi

set -eu

here=$(dirname "$0")
"$here/build_shared_ltp_package.sh" "$@"
cp "$here/testcases/blocked/needs-block-device.txt" "$1/"
