#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

# Native QEMU provides these devices. Log each skipped invocation when a
# kernelet lacks the required fixture.
with_fixture() {
    local fixture="$1"
    shift
    if [ ! -e "$fixture" ]; then
        echo "SKIP $PWD: $* (missing $fixture)"
        return 0
    fi
    "$@"
}
