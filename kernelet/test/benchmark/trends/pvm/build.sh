#!/bin/bash
# SPDX-License-Identifier: MPL-2.0
# Build both kernels from the verified upstream archive in a fresh source tree.
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0 OUTPUT_DIR" \
        "Build the host and guest kernels for the PVM benchmark."
    exit 0
fi

set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
out=$(realpath -m "$1")
revision=ff885a058861ee13f78f01a6997896b4db64ea0e
checksum=5bc735c6dda85f8f49d36279842ef9de01e24cbf89d9126c011e8758929017b4
mkdir -p "$out"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
curl --fail --silent --show-error --location --retry 3 \
    "https://codeload.github.com/virt-pvm/linux/tar.gz/$revision" -o linux.tar.gz
echo "$checksum  linux.tar.gz" | sha256sum -c -
mkdir src host guest
tar -xf linux.tar.gz --strip-components=1 -C src
# Keep rebuilt kernels identifiable across runner boots.
export KBUILD_BUILD_TIMESTAMP='2026-12-02 09:23:46 UTC' KBUILD_BUILD_USER=benchmark KBUILD_BUILD_HOST=pvm
for role in host guest; do
    cp "$here/host.config" "$role/.config"
    if [[ $role == guest ]]; then
        src/scripts/config --file guest/.config -d VIRTUALIZATION -e X86_PIE -e PVM_GUEST
    fi
    make -s -C src O="$tmp/$role" olddefconfig
    make -s -C src O="$tmp/$role" -j"$(nproc)" bzImage modules
    cp "$role/.config" "$out/$role.config"
done
grep -qx CONFIG_KVM_PVM=m host/.config
grep -qx CONFIG_PVM_GUEST=y guest/.config

mkdir -p outer/{bin,dev,proc,sys,firmware,lib} inner/pvm
cp -r "$here/identity" identity
make -s -C src O="$tmp/guest" M="$tmp/identity" modules
cp identity/pvm_identity.ko inner/
cp "$here/guest-init.sh" inner/pvm-init
cp /bin/busybox inner/pvm/busybox
cp /bin/busybox outer/bin/busybox
cp "$here/host-init.sh" outer/init
cp host/arch/x86/kvm/{kvm,kvm-pvm}.ko outer/
if [[ -f host/virt/lib/irqbypass.ko ]]; then cp host/virt/lib/irqbypass.ko outer/; fi
objcopy -S guest/vmlinux outer/vmlinux
qemu=$(realpath "$(command -v qemu-system-x86_64)")
cp "$qemu" outer/bin/qemu
firmware=$(dirname "$(dirname "$qemu")")/share/qemu
cp "$firmware"/{qboot.rom,pvh.bin,kvmvapic.bin} outer/firmware/
interp=$(LC_ALL=C readelf -l "$qemu" | sed -n 's/.*interpreter: \(.*\)]/\1/p')
install -D "$interp" "outer$interp"
while read -r lib; do cp -L "$lib" outer/lib/; done < <(ldd "$qemu" | awk '$2 == "=>" && $3 ~ /^\// {print $3}')

for role in inner outer; do
    (cd "$role" && find . -print0 | LC_ALL=C sort -z | cpio --quiet --null -o -H newc -R 0:0 | gzip -1n) > "$out/$role.cpio.gz"
done
cp host/arch/x86/boot/bzImage "$out/"
printf '%s\n' "$revision" > "$out/revision"
(cd "$out" && sha256sum bzImage host.config guest.config) > "$out/hashes"
sha256sum outer/vmlinux | sed 's|outer/||' >> "$out/hashes"
