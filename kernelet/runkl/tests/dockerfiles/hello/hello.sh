#!/bin/sh
# SPDX-License-Identifier: MPL-2.0

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Print the demo greeting inside a runkl container."
    exit 0
fi

printf '%s | v1 | cwd=%s | argc=%s | arg=%s\n' "$GREETING" "$PWD" "$#" "$1"
