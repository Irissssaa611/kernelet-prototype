#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

set -e

. /test/with_fixture.sh

cd "$(dirname "$0")"

./mem
with_fixture /sys/devices/pci0000:00 ./pci

echo "All device model tests passed."
