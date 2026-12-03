#!/bin/sh

# SPDX-License-Identifier: MPL-2.0

if [ "${1:-}" = "--help" ]; then
    printf '%s\n' "Usage: $0" \
        "Run the device regression tests from their installed directory."
    exit 0
fi

set -e

. /test/with_fixture.sh

./drm/device_node
./drm/gem_create_dumb_buffer
./drm/get_info
./drm/kms_properties
./drm/kms_resources
./drm/master

./pty/close_pty
./pty/open_ptmx
./pty/open_pty
./pty/open_pty_peer
./pty/pty_blocking
./pty/pty_packet_mode
./pty/signal_char
./pty/termios2

with_fixture /dev/tty0 ./vt/vt_font
with_fixture /dev/tty0 ./vt/vt_ioctl
with_fixture /dev/tty0 ./vt/vt_waitactive

./devtmpfs_mode
./evdev
./framebuffer
./full
./hwrng
./nvme
./random
./uevent
