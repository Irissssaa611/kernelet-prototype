#!/bin/busybox sh
# SPDX-License-Identifier: MPL-2.0
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Boot the inner PVM guest using /benchmark-args from the host initramfs."
    exit 0
fi

set -eu
export PATH=/bin LD_LIBRARY_PATH=/lib
/bin/busybox --install -s /bin
mount -t devtmpfs dev /dev
exec </dev/console >/dev/console 2>&1
mount -t proc proc /proc
mount -t sysfs sys /sys
if test -f /irqbypass.ko; then insmod /irqbypass.ko; fi
insmod /kvm.ko
insmod /kvm-pvm.ko
test -d /sys/module/kvm_pvm
test ! -d /sys/module/kvm_amd
test ! -d /sys/module/kvm_intel
cat /proc/modules
read -r workload cpus memory < /benchmark-args
# Keep asynchronous device messages out of the inner serial stream.
dmesg -n 1
echo PVM-HOST-READY
qemu -L /firmware -accel kvm -cpu host -machine q35,smm=off -no-user-config -nodefaults \
    -display none -serial stdio -monitor none -no-reboot -smp "$cpus" -m "${memory}M" \
    -bios /firmware/qboot.rom -kernel /vmlinux -initrd /workload.cpio.gz \
    -append "console=ttyS0 panic=-1 pti=off rdinit=/pvm-init -- $workload $cpus"
echo PVM-HOST-DONE
poweroff -f
