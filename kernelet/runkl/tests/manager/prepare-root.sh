#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Install official manager packages in a private Ubuntu root for the test VM.

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Install the manager fixture in the root filesystem under RUNKL_MANAGER_BUILD."
    exit 0
fi

set -eu

here=$(cd "$(dirname "$0")/../../.." && pwd)
out=${RUNKL_MANAGER_BUILD:-$here/.build/runkl-manager}
root=$out/root
mkdir -p "$out"

# Use the same systemd installation and cached demo image as the developer guide.
archive=/opt/kernelet/runkl/ubuntu24.04-manager-rootfs.tar.gz
test -f "$archive"
if [ -e "$root" ]; then
    echo "Refusing to overwrite existing manager rootfs: $root" >&2
    exit 1
fi
mkdir -p "$root"
tar -xpf "$archive" -C "$root"
