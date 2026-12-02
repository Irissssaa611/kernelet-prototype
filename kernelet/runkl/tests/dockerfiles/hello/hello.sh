#!/bin/sh
# SPDX-License-Identifier: MPL-2.0

printf '%s | v1 | cwd=%s | argc=%s | arg=%s\n' "$GREETING" "$PWD" "$#" "$1"
