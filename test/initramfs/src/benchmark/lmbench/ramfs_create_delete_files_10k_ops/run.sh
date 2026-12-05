#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

set -e

echo "*** Running the LMbench file system create/delete test (Ramfs) ***"

# Use LMbench's 5 ms sampling window. Its 1 s calibration fallback can
# create tens of thousands of 10 KiB files for each of the 300 samples.
ENOUGH=5000 /benchmark/bin/lmbench/lat_fs -s 10k -P 1 -W 30 -N 300
