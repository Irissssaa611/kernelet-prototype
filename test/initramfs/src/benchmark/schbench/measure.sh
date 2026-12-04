#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

# schbench records one RPS sample per reporting interval.
output=$(/benchmark/bin/schbench -F 256 -n 5 -r 90 -i 10 2>&1) || {
    status=$?
    printf '%s\n' "$output" >&2
    exit "$status"
}

# The percentile selectors expect the three histograms from the final report.
printf '%s\n' "$output" | awk '
    /^Wakeup Latencies percentiles / { report = "" }
    { report = report $0 "\n" }
    END { printf "%s", report }
'
