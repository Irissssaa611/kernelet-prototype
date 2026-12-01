#!/bin/sh
# SPDX-License-Identifier: MPL-2.0
set -eu

here=$(dirname "$0")
"$here/build_shared_ltp_package.sh" "$@"
cp "$here/testcases/blocked/needs-block-device.txt" "$1/"
