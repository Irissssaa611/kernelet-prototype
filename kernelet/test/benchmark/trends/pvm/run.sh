#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0 WORKLOAD|--probe CPUS MEMORY_MIB" \
        "Boot the PVM benchmark machine for one workload or a readiness probe."
    exit 0
fi

set -euo pipefail
name=$1 cpus=$2 memory=$3
images=kernelet/.build/benchmark-pvm
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
if [[ $name != --probe ]]; then
    make initramfs "BENCHMARK=$name" "SMP=$cpus"
    cat test/initramfs/build/initramfs.cpio.gz "$images/inner.cpio.gz" > "$tmp/workload.cpio.gz"
else
    cp "$images/inner.cpio.gz" "$tmp/workload.cpio.gz"
fi
# Linux accepts consecutive initramfs archives. The inner payload changes per workload.
printf '%s %s %s\n' "$name" "$cpus" "$memory" > "$tmp/benchmark-args"
(cd "$tmp" && printf '%s\n' workload.cpio.gz benchmark-args | cpio --quiet -o -H newc -R 0:0) | gzip -1n > "$tmp/payload.cpio.gz"
cat "$images/outer.cpio.gz" "$tmp/payload.cpio.gz" > "$tmp/initrd"
qemu-system-x86_64 -enable-kvm -cpu "$(make -s --no-print-directory -C kernelet print-qemu-cpu),+invtsc" \
    -smp "$((cpus > 1 ? cpus : 2))" -m 4G -display none -monitor none -serial stdio -no-reboot \
    -kernel "$images/bzImage" -initrd "$tmp/initrd" \
    -append "console=ttyS0 panic=-1 pti=off nokaslr" | tr -d '\r' | tee "$tmp/serial"
for marker in PVM-HOST-READY PVM-GUEST-READY "PVM-WORKLOAD-DONE $name" PVM-HOST-DONE; do
    grep -Fxq "$marker" "$tmp/serial" || { echo "Missing $marker" >&2; exit 1; }
done
