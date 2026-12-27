#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Run the memory regression tests from their installed directory."
    exit 0
fi

set -e

. /test/with_fixture.sh

./mmap/mmap_and_fork
./mmap/mmap_and_mprotect
./mmap/mmap_and_mremap
./mmap/mmap_beyond_the_file
./mmap/mmap_err
./mmap/mmap_holes
./mmap/mmap_readahead
./mmap/mmap_shared_filebacked
./mmap/mmap_vmrss
with_fixture /dev/vda ./mmap/rev_map_ext2
./mmap/rev_map_tmpfs

with_fixture /dev/vda ./page_cache_reclaim
