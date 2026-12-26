#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
if [[ ${1:-} == --help ]]; then
    echo 'Usage: [GUEST=asterinas|linux] [SMP=n] bench-virtio-vsock.sh'
    echo 'Starts native AF_VSOCK peers on this machine and runs the stream benchmark in a VirtIO Vsock guest.'
    echo 'GUEST=asterinas (default) runs make run_kernel VSOCK=on BENCHMARK=vsock/stream.'
    echo 'GUEST=linux boots the comparator Linux built by make -C kernelet benchmark-linux-baseline;'
    echo 'BENCHMARK_LINUX_DIR names its build tree if it is not kernelet/.build/benchmark-linux-6.16.'
    exit 0
fi
set -euo pipefail
repo=$(cd -- "$(dirname -- "$0")/../../.." && pwd)
cd "$repo"
export CARGO_NET_OFFLINE=true
make -C kernelet/endovisor/userspace
logs="$repo/kernelet/.build/typedio-vsock/virtio-host"
mkdir -p "$logs"
pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    wait || true
}
trap cleanup EXIT
# Boots an unpatched Linux guest with the same virtual machine settings as the
# standalone Asterinas guest and runs the same guest program in it.
run_linux_guest() {
    local linux=${BENCHMARK_LINUX_DIR:-$repo/kernelet/.build/benchmark-linux-6.16}
    local tools=$repo/kernelet/.build/vsock-tools
    local stage=$repo/kernelet/.build/typedio-vsock/virtio-linux
    local serial=$stage/serial.log
    local modules=(vsock vmw_vsock_virtio_transport_common vmw_vsock_virtio_transport) module
    if [[ ! -f $linux/arch/x86/boot/bzImage ]]; then
        echo "no Linux image in $linux; run make -C kernelet benchmark-linux-baseline" >&2
        exit 1
    fi
    # The benchmark configuration builds VirtIO Vsock as modules.
    local targets=()
    for module in "${modules[@]}"; do targets+=("net/vmw_vsock/$module.ko"); done
    make -s -C "$linux" "${targets[@]}" >/dev/null
    rm -rf "$stage"
    mkdir -p "$stage/root/modules" "$stage/root/tests" "$stage/root/dev" "$stage/root/proc" "$stage/root/sys"
    gcc -static -O2 -Wall -Wextra -o "$stage/root/init" kernelet/tools/linux-init.c
    for module in "${modules[@]}"; do
        cp "$linux/net/vmw_vsock/$module.ko" "$stage/root/modules/"
        echo "$module.ko" >>"$stage/root/modules/order"
    done
    cp "$tools/vsock_bench" "$stage/root/vsock_bench"
    cp "$tools/typedio-vsock-bench-guest" "$stage/root/tests/10-vsock-bench"
    (
        cd "$stage/root"
        find . -mindepth 1 -type d -printf 'dir /%P %m 0 0\n'
        echo 'nod /dev/console 0600 0 0 c 5 1'
        find . -type f -printf "file /%P $stage/root/%P %m 0 0\n"
    ) >"$stage/initramfs.list"
    "$linux/usr/gen_init_cpio" "$stage/initramfs.list" | gzip -1 >"$stage/initramfs.cpio.gz"
    timeout "${TIMEOUT:-1800}" qemu-system-x86_64 -enable-kvm \
        -cpu "${BENCHMARK_QEMU_CPU:-Icelake-Server,+x2apic,+vmx}" \
        -machine q35,kernel-irqchip=split -smp "${SMP:-1}" -m "${MEM:-8G}" \
        -display none -no-reboot -monitor none \
        -kernel "$linux/arch/x86/boot/bzImage" -initrd "$stage/initramfs.cpio.gz" \
        -append 'console=ttyS0 panic=-1 mitigations=off hugepages=0 transparent_hugepage=never quiet' \
        -device vhost-vsock-pci,id=vhost-vsock-pci0,guest-cid=3,disable-legacy=on,disable-modern=off \
        -serial "file:$serial" </dev/null
    cat "$serial"
    grep -q 'TYPEDIO-VSOCK-BENCH: PASS guest ALL' "$serial"
}
port=9000
for mode in sink source; do
    for size in 4096 16384 65536 262144 1048576; do
        kernelet/.build/vsock-tools/vsock-host-bench "$mode" listen "$port" --size "$size" --bytes 8589934592 --fast >"$logs/$port.log" 2>&1 &
        pids+=("$!")
        port=$((port + 1))
    done
done
kernelet/.build/vsock-tools/vsock-host-bench echo listen 9010 --size 64 --fast >"$logs/9010.log" 2>&1 &
pids+=("$!")
# Wait for explicit listener readiness before booting the native guest.
for port in {9000..9010}; do
    for attempt in {1..100}; do
        if grep -q 'READY vsock-bench' "$logs/$port.log"; then break; fi
        if grep -q 'FAIL' "$logs/$port.log"; then cat "$logs/$port.log"; exit 1; fi
        sleep 0.05
    done
    grep -q 'READY vsock-bench' "$logs/$port.log"
done
if [[ ${GUEST:-asterinas} == linux ]]; then
    run_linux_guest
else
    make run_kernel VSOCK=on BENCHMARK=vsock/stream AUTO_TEST=none SMP="${SMP:-1}"
fi
for pid in "${pids[@]}"; do wait "$pid"; done
pids=()
cat "$logs"/*.log
echo 'VIRTIO-VSOCK-BENCH: PASS host ALL'
