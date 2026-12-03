#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
# Run the shared image build with the kernelet test sources.
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0 MAKE [MAKE_ARGS...]" \
        "Build the Kernelet initramfs from the selected test sources and the shared Nix recipes."
    exit 0
fi

set -eu

here=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
native=$repo/test/initramfs
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

# Nix imports individual sources into the store. Resolve checkout-relative
# links before that import and preserve the layout used by the shared recipes.
mkdir -p "$stage/test/initramfs"
cd "$stage/test/initramfs"
cp -RL "$here/src" .
cp -R "$native/nix" "$native/etc" .
ln -s "$repo/distro" "$stage/distro"
ln -s "$repo/flake.lock" "$stage/flake.lock"
"$@" -f "$native/Makefile"
