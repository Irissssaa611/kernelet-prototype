#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Exercise management refusals before a carrier starts, inside the test VM."""

import sys
from contextlib import ExitStack
import errno
import fcntl
import os
from pathlib import Path
import resource
import socket
import struct


def request(fd, command, data):
    # Mutating a bytearray returns the ioctl result (including a newly opened fd).
    opcode = (1 << 30) | (len(data) << 16) | (0xEB << 8) | command
    return fcntl.ioctl(fd, opcode, bytearray(data), True)


def must_fail(expected, operation, *args):
    try:
        operation(*args)
    except OSError as error:
        if error.errno == expected:
            return
        raise
    raise AssertionError(f"expected {os.strerror(expected)}")


def main():
    root = Path("/sys/fs/cgroup")
    group = root / f"runkl-uapi-{os.getpid()}"
    group.mkdir()
    try:
        (group / "cgroup.procs").write_text("0")
        with ExitStack() as files:
            system = files.enter_context(open("/dev/endovisor", "r+b", buffering=0)).fileno()
            image = files.enter_context(open("/usr/libexec/runkl/asterinas.image", "rb")).fileno()
            kind = request(system, 1, struct.pack("=iI32s", image, 0, b"runkl-uapi-test"))
            files.callback(request, system, 3, struct.pack("=I", kind))

            create = struct.pack("=IIQQQQII", kind, 1, 2 << 20, 2 << 20, 32, 0, 0, 0)
            sandbox = request(system, 4, create)
            files.callback(os.close, sandbox)

            # No exec descriptor was delivered after exhausting the descriptor table.
            limit = resource.getrlimit(resource.RLIMIT_NOFILE)
            try:
                resource.setrlimit(resource.RLIMIT_NOFILE, (0, limit[1]))
                must_fail(errno.EMFILE, request, sandbox, 0x10, struct.pack("=I", 0))
            finally:
                resource.setrlimit(resource.RLIMIT_NOFILE, limit)

            control, host_control = socket.socketpair()
            stream, host_stream = socket.socketpair()
            for endpoint in (control, host_control, stream, host_stream):
                files.enter_context(endpoint)
            token = os.urandom(16)

            def manage(pidfd):
                return request(sandbox, 0x19, struct.pack("=16siiiI", token, control.fileno(),
                                                          stream.fileno(), pidfd, 0))

            # PIDFD_THREAD uses O_EXCL in Linux's pidfd_open ABI.
            thread = os.pidfd_open(os.getpid(), os.O_EXCL)
            files.callback(os.close, thread)
            must_fail(errno.EINVAL, manage, thread)

            process = os.pidfd_open(os.getpid())
            files.callback(os.close, process)
            manage(process)
            must_fail(errno.EBUSY, manage, process)

            request(sandbox, 0x15, struct.pack("=I", 0))
            assert len(os.read(sandbox, 144)) == 144
            fcntl.ioctl(sandbox, 0xEB1A)
            must_fail(errno.ENOENT, request, system, 5, token)
            must_fail(errno.ENOENT, fcntl.ioctl, sandbox, 0xEB1A)
    finally:
        (root / "cgroup.procs").write_text("0")
        group.rmdir()
    print("PASS managed sandbox survives failed exec-fd allocation and rejects thread pidfds")


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print('Usage: managed-sandbox.py\nExercise management refusals before a carrier starts, inside the test VM.')
        sys.exit(0)
    main()
