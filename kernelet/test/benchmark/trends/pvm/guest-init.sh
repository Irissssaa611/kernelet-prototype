#!/pvm/busybox sh
# SPDX-License-Identifier: MPL-2.0
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0 WORKLOAD|--probe CPUS" \
        "Initialize the inner PVM guest and run the selected benchmark."
    exit 0
fi

set -eu
bb=/pvm/busybox
export PATH=/bin:/sbin:/usr/bin:/usr/sbin:/benchmark
$bb mkdir -p /dev /proc /sys /tmp /ramfs
$bb mount -t devtmpfs dev /dev
exec </dev/console >/dev/console 2>&1
$bb mount -t proc proc /proc
$bb mount -t sysfs sys /sys
$bb insmod /pvm_identity.ko
$bb dmesg | $bb grep -q 'pvm-benchmark: X86_FEATURE_KVM_PVM_GUEST=1'
test "$($bb grep -c '^processor' /proc/cpuinfo)" = "$2"
$bb dmesg -n 1
echo PVM-GUEST-READY
if [ "$1" != --probe ]; then
    $bb ip link set lo up
    $bb mount -t tmpfs -o size=100%,mode=1777 tmpfs /tmp
    cd /tmp
    /bin/sh "/benchmark/$1/run.sh"
fi
echo "PVM-WORKLOAD-DONE $1"
$bb poweroff -f
