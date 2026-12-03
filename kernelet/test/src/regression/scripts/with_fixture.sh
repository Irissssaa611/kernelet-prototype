#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

# Native QEMU provides these devices. Log each skipped invocation when a
# kernelet lacks the required fixture.
if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Source this file to use with_fixture PATH COMMAND [ARGS...] in a guest test."
    exit 0
fi

with_fixture() {
    local fixture="$1"
    shift
    if [ ! -e "$fixture" ]; then
        echo "SKIP $PWD: $* (missing $fixture)"
        return 0
    fi
    "$@"
}
