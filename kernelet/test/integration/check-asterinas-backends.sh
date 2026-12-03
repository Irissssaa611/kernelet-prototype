#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
# Inspect resolved target dependencies. Cargo.lock contains both optional packages.
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Check the Cargo dependency graph for each Asterinas backend. CARGO selects the executable."
    exit 0
fi

set -eu

manifest=$(dirname "$0")/../../../Cargo.toml
check_backend() {
    expected=$1
    shift
    tree=$("${CARGO:-cargo}" tree --manifest-path "$manifest" --locked --offline \
        --target x86_64-unknown-none --edges normal --prefix none "$@")
    actual=$(printf '%s\n' "$tree" | awk '$1 == "ostd" || $1 == "vostd" {print $1}' | sort -u)
    if [ "$actual" != "$expected" ]; then
        printf 'Expected only %s for %s, found [%s]\n' "$expected" "$*" "$actual" >&2
        exit 1
    fi
    if [ "$expected" = vostd ]; then
        packages=$(printf '%s\n' "$tree" | awk '{print $1}' | sort -u)
        printf '%s\n' "$packages" | grep -Fxq aster-bigtcp || {
            echo "Missing the guest IP stack" >&2
            exit 1
        }
        if printf '%s\n' "$packages" | grep -Ex 'aster-(virtio|framebuffer|nvme)'; then
            echo "Unexpected hardware driver in the kernelet image" >&2
            exit 1
        fi
    fi
    printf '%s selects %s\n' "$*" "$actual"
}

check_backend ostd -p asterinas
check_backend ostd -p asterinas --no-default-features
check_backend vostd -p aster-core --no-default-features --features kernelet
