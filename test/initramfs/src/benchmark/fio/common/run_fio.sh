#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

set -e

# Delimit the JSON so the host can separate it from guest console messages.
# Keep these markers in sync with parse_result.sh and
# kernelet/test/benchmark/run-asterinas-benchmarks.py.
echo FIO_RESULT_BEGIN
/benchmark/bin/fio "$@" --output-format=json --eta=never
echo FIO_RESULT_END
