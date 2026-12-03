#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Run the fs/sysfs/device regression tests from their installed directory."
    exit 0
fi

set -e

. /test/with_fixture.sh

cd "$(dirname "$0")"

./mem
with_fixture /sys/devices/pci0000:00 ./pci

echo "All device model tests passed."
