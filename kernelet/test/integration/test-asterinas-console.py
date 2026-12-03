# SPDX-License-Identifier: MPL-2.0
"""Drive the interactive QEMU serial console through a host terminal."""

import errno
import os
import pty
import select
import subprocess
import sys
import time


def exercise(terminal):
    pending = b""

    def expect(marker, timeout=30):
        nonlocal pending
        deadline = time.monotonic() + timeout
        while marker not in pending:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([terminal], [], [], remaining)[0]:
                raise RuntimeError(f"timeout waiting for {marker!r}: {pending[-2000:]!r}")
            try:
                data = os.read(terminal, 8192)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                data = b""
            if not data:
                raise RuntimeError(f"console closed before {marker!r}: {pending[-2000:]!r}")
            pending = pending[-8192:] + data
        pending = pending.split(marker, 1)[1]

    expect(b"Spawn a shell by default.", timeout=120)
    expect(b"# ")
    # The shell must resolve both commands through the guest's PATH.
    os.write(terminal, b"ls -1 / | cat\r")
    expect(b"\nproc")
    expect(b"# ")
    os.write(terminal, b"printf 'GUEST-%s\\n' READY\r")
    expect(b"GUEST-READY")
    expect(b"# ")
    # Print the marker from the foreground job after ash gives it the terminal.
    os.write(terminal, b"/bin/sh -c 'printf JOB-%s RUNNING; while :; do :; done'\r")
    expect(b"JOB-RUNNING")
    os.write(terminal, b"\x03")
    expect(b"# ")
    os.write(terminal, b"printf 'STATUS-%s\\n' \"$?\"\r")
    expect(b"STATUS-130")
    expect(b"# ")
    os.write(terminal, b"exit 0\r")


def main():
    terminal, guest_stdio = pty.openpty()
    try:
        with subprocess.Popen(sys.argv[1:], stdin=guest_stdio, stdout=guest_stdio,
                              stderr=guest_stdio) as qemu:
            os.close(guest_stdio)
            try:
                exercise(terminal)
                if qemu.wait(timeout=15):
                    raise RuntimeError(f"QEMU exited with status {qemu.returncode}")
            finally:
                qemu.kill()
    finally:
        os.close(terminal)
    print("PASS: interactive Asterinas shell, foreground SIGINT and shutdown")


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print('Usage: test-asterinas-console.py QEMU [QEMU_ARGS...]\nDrive the interactive QEMU serial console through a host terminal.')
        sys.exit(0)
    main()
