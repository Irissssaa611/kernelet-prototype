#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
set -eu
if [ "${1:-}" = --help ]; then
    echo "Usage: $0 {read|write|randread|randwrite}"
    exit 0
fi
case "$1" in
    read|write) bs=1M ;;
    randread|randwrite) bs=4k ;;
    *) exit 2 ;;
esac

# Never write to an ordinary VM disk. The first MiB holds the host's marker.
disk=/dev/vda
if [ ! -b "$disk" ] || [ "$(dd if="$disk" bs=512 count=1 2>/dev/null | head -n 1)" != fio-raw-scratch-v1 ]; then
    echo "Missing disposable fio disk" >&2
    exit 1
fi
if grep -q "^$disk " /proc/mounts; then
    echo "Refusing to benchmark a mounted disk" >&2
    exit 1
else
    # Only a successful search with no match means the disk is unmounted.
    [ "$?" -eq 1 ] || exit 1
fi
exec sh /benchmark/fio/common/run_fio.sh -name="$1" -rw="$1" -filename="$disk" \
    -offset=1M -size=1G -bs="$bs" -direct=1 -ioengine=sync -numjobs=1 \
    -time_based=1 -ramp_time=5 -runtime=20
