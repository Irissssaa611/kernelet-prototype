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
linux=$out/linux-6.12
mkdir -p "$out"

exec 9>"$out/kernel-build.lock"
flock 9

make linux BUILD="$out" FRAGMENT="$here/linux/runkl.config.fragment" JOBS="${JOBS:-16}"

# Kbuild writes objects beside the module's inputs. Keep those objects
# separate from modules built for the normal teaching-kernel configuration.
module="$out/module"
mkdir -p "$module/uapi"
for source in endovisor/Makefile endovisor/*.c endovisor/*.S endovisor/kernelet.h; do
    case "$source" in *.mod.c) continue;; esac
    cp -p "$source" "$module/"
done
cp -p endovisor/uapi/endovisor.h "$module/uapi/"
make module DIR="$module" LINUX_DIR="$linux" JOBS="${JOBS:-16}"

cp "$linux/arch/x86/boot/bzImage" "$out/bzImage"
cp "$module/endovisor.ko" "$out/endovisor.ko"
