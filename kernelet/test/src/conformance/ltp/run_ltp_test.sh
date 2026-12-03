#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Run the selected LTP cases. CONFORMANCE_TEST_SELECTOR selects cases."
    exit 0
fi

LTP_DIR=$(dirname "$0")
TEST_TMP_DIR=${CONFORMANCE_TEST_WORKDIR:-/tmp}
KIRK_TMP_DIR=${KIRK_TMP_DIR:-/tmp}
JSON_REPORT=$TEST_TMP_DIR/result.json
RESULT=0

set -- --run-suite syscalls
if [ -n "${CONFORMANCE_TEST_SELECTOR:-}" ] ||
    [ -b "${LTP_DEV:-/dev/vdc}" ]; then
    # An explicit selector reruns the named programs with native diagnostics.
    export LTP_DEV=${LTP_DEV:-/dev/vdc}
elif [ ! -e /dev/loop-control ] && [ ! -b /dev/loop0 ]; then
    # LTP acquires a disk before executing these binaries, including its
    # all-filesystems tests. Kirk's skip file contains exact-name regexps.
    disk_cases=$LTP_DIR/needs-block-device.txt
    awk 'NR == FNR { if ($1 ~ /^\^/) blocked[$1] = 1; next }
        ("^" $1 "$") in blocked { print "SKIP " $1 " (LTP needs a test disk or loop device)" }
    ' "$disk_cases" "$LTP_DIR/runtest/syscalls" || exit 1
    set -- "$@" --skip-file "$disk_cases"
fi
export LTP_TIMEOUT_MUL=5
export LTPROOT=$LTP_DIR
export TMPDIR=$TEST_TMP_DIR
export LTP_COLORIZE_OUTPUT=0
export KCONFIG_SKIP_CHECK=1

chmod 1777 "$TEST_TMP_DIR" 2>/dev/null || true
rm -f "$JSON_REPORT"
if [ "$KIRK_VERBOSE" = "1" ]; then
    set -- "$@" --verbose
fi

CREATE_ENTRIES=1 "$LTP_DIR/kirk" --no-colors --tmp-dir "$KIRK_TMP_DIR" \
    --json-report "$JSON_REPORT" "$@"
if [ $? -ne 0 ]; then
    RESULT=1
fi

if [ -f "$JSON_REPORT" ]; then
    STATS_BLOCK=$(sed -n '/"stats": {/,/}/p' "$JSON_REPORT")
    if ! echo "$STATS_BLOCK" | grep -q '"failed": 0' ||
       ! echo "$STATS_BLOCK" | grep -q '"broken": 0' ||
       ! echo "$STATS_BLOCK" | grep -q '"warnings": 0'; then
        RESULT=1
    fi
else
    RESULT=1
fi

exit $RESULT
