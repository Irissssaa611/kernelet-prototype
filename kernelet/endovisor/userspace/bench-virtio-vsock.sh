#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
if [[ ${1:-} == --help ]]; then
    echo 'Usage: [GUEST=asterinas|linux] [SMP=n] bench-virtio-vsock.sh'
    echo 'Starts native AF_VSOCK peers on this machine and runs the stream benchmark in a VirtIO Vsock guest.'
    echo 'GUEST=asterinas (default) runs make run_kernel VSOCK=on BENCHMARK=vsock/stream.'
    echo 'GUEST=linux boots the comparator Linux built by make -C kernelet benchmark-linux-baseline;'
    echo 'BENCHMARK_LINUX_DIR names its build tree if it is not the Makefile-selected benchmark Linux tree.'
    exit 0
fi
set -euo pipefail
if (($#)); then
    echo "unexpected argument '$1'; set GUEST and SMP in the environment" >&2
    exit 2
fi
case ${GUEST:=asterinas} in
    asterinas|linux) ;;
    *) echo "GUEST must be asterinas or linux: $GUEST" >&2; exit 2 ;;
esac
: "${SMP:=1}" "${MEM:=8G}" "${BENCHMARK_QEMU_CPU:=Icelake-Server,+x2apic,+vmx}"
export SMP MEM BENCHMARK_QEMU_CPU
repo=$(cd -- "$(dirname -- "$0")/../../.." && pwd)
cd "$repo"
export CARGO_NET_OFFLINE=true
tools="$repo/kernelet/.build/vsock-tools"
linux=${BENCHMARK_LINUX_DIR:-$(make -s --no-print-directory -C "$repo/kernelet" \
    --eval='print-baseline-dir: ; @echo "$(BENCHMARK_LINUX_DIR)"' print-baseline-dir)}
if [[ $GUEST == linux && ! -f $linux/arch/x86/boot/bzImage ]]; then
    echo "no Linux image in $linux; run make -C kernelet benchmark-linux-baseline" >&2
    exit 1
fi
logs="$repo/kernelet/.build/typedio-vsock/virtio-host"
mkdir -p "$logs"
# Both guests use the same listeners, log files and guest CID.
exec 9>"$logs/.lock"
flock -n 9 || { echo "A VirtIO Vsock benchmark is already running in this checkout" >&2; exit 1; }
make -C kernelet/endovisor/userspace
pids=()
cleanup() {
    for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
    wait || true
}
trap cleanup EXIT
# Boots an unpatched Linux guest with the same virtual machine settings as the
# standalone Asterinas guest and runs the same guest program in it.
run_linux_guest() {
    local stage=$repo/kernelet/.build/typedio-vsock/virtio-linux
    local serial=$stage/serial.log
    local modules=(vsock vmw_vsock_virtio_transport_common vmw_vsock_virtio_transport)
    local module
    # The benchmark configuration builds VirtIO Vsock as modules.
    local targets=()
    for module in "${modules[@]}"; do targets+=("net/vmw_vsock/$module.ko"); done
    make -s -C "$linux" "${targets[@]}" >/dev/null
    rm -rf "$stage"
    mkdir -p "$stage/root/modules" "$stage/root/tests" "$stage/root/dev" "$stage/root/proc" "$stage/root/sys"
    for module in "${modules[@]}"; do
        cp "$linux/net/vmw_vsock/$module.ko" "$stage/root/modules/"
        echo "$module.ko" >>"$stage/root/modules/order"
    done
    cp "$tools/vsock_bench" "$stage/root/vsock_bench"
    # This shell-free initramfs reuses the same matrix runner as TypedIO.
    # Outside PID 1 it returns to linux-init, which unloads modules and powers off.
    cp "$tools/typedio-vsock-bench-guest" "$stage/root/tests/10-vsock-bench"
    make -C "$repo/kernelet" initramfs -o "$linux/usr/gen_init_cpio" \
        "GEN_INIT_CPIO=$linux/usr/gen_init_cpio" "STAGE=$stage/root" \
        "INIT=$stage/init" "INITRAMFS=$stage/initramfs.cpio.gz" \
        "INITRAMFS_LIST=$stage/initramfs.list"
    local status=0
    # The Vsock device options mirror tools/qemu_args.sh for both baselines.
    timeout "${TIMEOUT:-1800}" qemu-system-x86_64 -enable-kvm \
        -cpu "$BENCHMARK_QEMU_CPU" \
        -machine q35,kernel-irqchip=split -smp "$SMP" -m "$MEM" \
        -display none -no-reboot -monitor none \
        -kernel "$linux/arch/x86/boot/bzImage" -initrd "$stage/initramfs.cpio.gz" \
        -append 'console=ttyS0 panic=-1 mitigations=off hugepages=0 transparent_hugepage=never quiet' \
        -device vhost-vsock-pci,id=vhost-vsock-pci0,guest-cid=3,disable-legacy=on,disable-modern=off \
        -serial "file:$serial" </dev/null || status=$?
    if [[ -f $serial ]]; then cat "$serial"; fi
    if ((status)); then
        echo "Linux guest: QEMU exited $status (console: $serial)" >&2
        return "$status"
    fi
    grep -q 'TYPEDIO-VSOCK-BENCH: PASS guest ALL' "$serial"
}
ports=()
matrix=$("$tools/vsock_bench" --matrix)
[[ -n $matrix ]]
while read -r guest mode size bytes port; do
    "$tools/vsock-host-bench" "$mode" listen "$port" --size "$size" --bytes "$bytes" --fast >"$logs/$port.log" 2>&1 &
    pids+=("$!")
    ports+=("$port")
done <<<"$matrix"
# Wait for explicit listener readiness before booting the native guest.
for port in "${ports[@]}"; do
    for attempt in {1..100}; do
        if grep -q 'READY vsock-bench' "$logs/$port.log"; then break; fi
        if grep -q 'FAIL' "$logs/$port.log"; then cat "$logs/$port.log"; exit 1; fi
        sleep 0.05
    done
    grep -q 'READY vsock-bench' "$logs/$port.log"
done
# Keep the guest stream separate. Each host peer prints the opposite direction.
case $GUEST in
    linux) run_linux_guest | tee "$logs/guest.log" ;;
    asterinas)
        make run_kernel VSOCK=on BENCHMARK=vsock/stream AUTO_TEST=none SMP="$SMP" 2>&1 |
            tee "$logs/guest.log"
        ;;
esac
python3 kernelet/test/integration/bench-typedio-vsock.py --build "$repo/kernelet/.build" \
    --cpus "$SMP" --guest-log "$logs/guest.log"
for pid in "${pids[@]}"; do wait "$pid"; done
pids=()
for port in "${ports[@]}"; do cat "$logs/$port.log"; done
echo 'VIRTIO-VSOCK-BENCH: PASS host ALL'
