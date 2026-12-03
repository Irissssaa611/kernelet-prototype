#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Boot the manager fixture on the patched host kernel. Persist guest evidence
# on the disk so a failed manager command can be inspected after poweroff.

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Boot the prepared manager test VM. RUNKL_MANAGER_BUILD selects its artifacts."
    exit 0
fi

set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
top=$(cd "$here/../../.." && pwd)
work=${RUNKL_MANAGER_BUILD:-$top/.build/runkl-manager}
stage=$work/root
test -x "$stage/usr/bin/docker"
test -x "$stage/usr/bin/podman"
test -x "$stage/usr/bin/ctr"

make -C "$top" image
make -C "$top/runkl" install DESTDIR="$stage" IMAGE="$top/.build/asterinas.image"

install -D -m644 "$work/endovisor.ko" "$stage/opt/runkl/endovisor.ko"
install -m755 "$here/init.sh" "$stage/opt/runkl/init"
install -m755 "$here/managed-sandbox.py" "$stage/opt/runkl/managed-sandbox.py"
install -m755 "$here/verify.py" "$stage/opt/runkl/verify.py"
install -m644 "$here/manager-commands.md" "$stage/opt/runkl/manager-commands.md"
install -m755 "$here/../cli.sh" "$stage/opt/runkl/cli.sh"
install -m644 "$here/../cli.py" "$stage/opt/runkl/cli.py"
install -m644 "$here/alpine-image.txt" "$stage/opt/runkl/image"
install -Dm644 "$here/capture-config.json" "$stage/opt/runkl/hooks/00-capture.json"
install -Dm644 "$top/tools/docker/manager-daemon.json" "$stage/etc/docker/daemon.json"
make -C "$top/runkl" install-profile DESTDIR="$stage"
# Match the development image's Podman storage configuration for guide commands.
mkdir -p "$stage/etc/containers"
printf '%s\n' '[storage]' 'driver = "vfs"' \
    'graphroot = "/var/lib/containers/storage"' 'runroot = "/run/containers/storage"' \
    > "$stage/etc/containers/storage.conf"
install -Dm644 "$stage/opt/runkl/podman-hooks/90-profile.json" "$stage/opt/runkl/hooks/90-profile.json"

disk=$(mktemp "$work/manager-XXXXXXXX.ext4")
truncate -s 4G "$disk"
mke2fs -q -t ext4 -d "$stage" "$disk"

log=$disk.serial
echo "Manager disk $disk, serial log $log"
cpu=$(make -s --no-print-directory -C "$top" print-qemu-cpu)
timeout --foreground 20m qemu-system-x86_64 -machine q35,accel=kvm -cpu "$cpu,+invtsc" \
    -smp 2 -m 4096 -no-reboot -display none -monitor none -serial stdio \
    -kernel "$work/bzImage" -drive "file=$disk,format=raw,if=virtio" \
    -nic none \
    -append 'root=/dev/vda rw rootwait console=ttyS0 panic=-1 init=/opt/runkl/init' \
    </dev/null | tee "$log"

grep -q '^RUNKL-MANAGER-ACCEPTANCE PASS' "$log"

# Reboot the same installed filesystem through Ubuntu's ordinary service startup.
# This exercises the serial login and manager commands as well as the fixture.
python3 "$here/boot-guide.py" --disk "$disk" --kernel "$work/bzImage" \
    --log "$disk.systemd.serial"
