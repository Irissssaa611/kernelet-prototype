#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Run the io regression tests from their installed directory."
    exit 0
fi

set -e

. /test/with_fixture.sh

./epoll/epoll_cycle
./epoll/epoll_err
./epoll/poll_duplicate
./epoll/poll_err
./epoll/test_epoll_pwait.sh

./eventfd2/eventfd2
./eventfd2/eventfd2_err

./file_io/access_err
with_fixture /dev/vdb ./file_io/block_device
./file_io/fcntl_lock
./file_io/fcntl_owner
./file_io/fcntl_status_flags
./file_io/file_err
./file_io/iovec_err
