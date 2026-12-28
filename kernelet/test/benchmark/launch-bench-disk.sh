#!/busybox sh
# SPDX-License-Identifier: MPL-2.0
# Outer Linux runs this script before the ordinary Kernelet launcher.
set -eu
if [ "${1:-}" = --help ]; then
    echo "Usage: launch-bench-disk.sh (inside the benchmark initramfs)"
    exit 0
fi

/busybox mkdir /bench
/busybox mount -t tmpfs -o size=2304m,noswap tmpfs /bench
/busybox zcat /disk.img.gz > /bench/disk.img
size=$(/busybox stat -c %s /bench/disk.img)
echo "TypedIO Block: /bench/disk.img ($size bytes on tmpfs, noswap)"
exec /launch-asterinas
