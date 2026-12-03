#!/bin/bash
# SPDX-License-Identifier: MPL-2.0

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Initialize the manager test VM and run the installed manager checks."
    exit 0
fi

set -eu
[[ $$ == 1 ]] || { echo 'This init runs as PID 1 of the manager VM.' >&2; exit 1; }

shutdown_vm() {
    sync
    python3 -c 'import ctypes; ctypes.CDLL(None).reboot(0x4321fedc)'
}

trap shutdown_vm EXIT
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

mount -t proc proc /proc
mount -t sysfs sysfs /sys
mountpoint -q /dev || mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts /dev/shm
mount -t devpts devpts /dev/pts -o newinstance,ptmxmode=0666,mode=0620
ln -sf pts/ptmx /dev/ptmx
mount -t tmpfs shm /dev/shm -o mode=1777
mount -t tmpfs tmpfs /run
mount -t cgroup2 cgroup2 /sys/fs/cgroup
mount --make-rshared /

ip link set lo up
mkdir -p /var/log/runkl /run/containers
insmod /opt/runkl/endovisor.ko
python3 -u /opt/runkl/managed-sandbox.py

containerd --log-level info >/var/log/runkl/containerd.log 2>&1 &
for ((i=0;i<100;i++)); do
    if ctr version >/dev/null 2>&1; then break; fi
    sleep .1
done

dockerd --containerd=/run/containerd/containerd.sock >/var/log/runkl/docker.log 2>&1 &
for ((i=0;i<100;i++)); do
    if docker info >/dev/null 2>&1; then break; fi
    sleep .1
done

set +e
python3 -u /opt/runkl/verify.py 2>&1 | tee /var/log/runkl/acceptance.log
rc=${PIPESTATUS[0]}
if [[ $rc == 0 ]]; then echo 'RUNKL-MANAGER-ACCEPTANCE PASS'; else echo "RUNKL-MANAGER-ACCEPTANCE FAIL ($rc)"; fi
exit "$rc"
