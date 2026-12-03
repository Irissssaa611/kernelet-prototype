#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Report successful Asterinas userspace boot."
    exit 0
fi

set -e

echo "Successfully booted."
