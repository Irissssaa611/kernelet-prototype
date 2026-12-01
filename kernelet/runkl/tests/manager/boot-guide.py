#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Boot the prepared guide installation with systemd and test its commands offline.

Pass a disposable ext4 disk populated from the manager fixture, its matching
bzImage and a serial log destination. The disk must include verify.py and the
manager command fixture as installed by boot.sh. Unlike the full acceptance init, this
test exercises Ubuntu's real startup, serial autologin and container services.
"""

import argparse
import os
import pty
import re
import select
import subprocess
import time
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--disk", type=Path, required=True)
    parser.add_argument("--kernel", type=Path, required=True)
    parser.add_argument("--log", type=Path, required=True)
    args = parser.parse_args()
    master, slave = pty.openpty()
    cpu = subprocess.check_output(
        ["make", "-s", "--no-print-directory", "-C", str(Path(__file__).resolve().parents[3]),
         "print-qemu-cpu"], text=True,
    ).strip()
    command = ["qemu-system-x86_64", "-machine", "q35,accel=kvm", "-cpu", cpu + ",+invtsc",
               "-smp", "2", "-m", "4096", "-no-reboot", "-display", "none", "-monitor", "none",
               "-serial", "stdio", "-kernel", str(args.kernel), "-drive",
               f"file={args.disk},format=raw,if=virtio", "-nic", "none",
               "-append", "root=/dev/vda rw rootwait console=ttyS0"]
    started = time.monotonic()
    vm = subprocess.Popen(command, stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
    os.close(slave)
    pending = b""
    try:
        with args.log.open("wb", buffering=0) as log:
            def until(pattern, timeout=150):
                nonlocal pending
                deadline = time.monotonic() + timeout
                while True:
                    match = re.search(pattern, pending, re.M)
                    if match:
                        result = pending[:match.end()]
                        pending = pending[match.end():]
                        return result
                    if not select.select([master], [], [], max(0, deadline - time.monotonic()))[0]:
                        raise TimeoutError(f"waiting for {pattern!r}; see {args.log}")
                    data = os.read(master, 65536)
                    if not data:
                        raise RuntimeError("VM console closed before validation completed")
                    log.write(data)
                    pending += data.replace(b"\r", b"")

            def send(command):
                os.write(master, command.encode() + b"\n")

            until(rb"root@[^\n]*# ")
            send("insmod /opt/runkl/endovisor.ko && "
                 "systemctl is-active --quiet docker containerd && "
                 "python3 -u /opt/runkl/verify.py --case guide; "
                 "printf '\\nRUNKL-GUIDE-RESULT:%s\\n' \"$?\"")
            result = until(rb"^RUNKL-GUIDE-RESULT:[0-9]+$", timeout=180)
            if not result.endswith(b"RUNKL-GUIDE-RESULT:0"):
                raise RuntimeError(f"systemd guide validation failed; see {args.log}")
            send("poweroff")
            until(rb"reboot: Power down")
            vm.wait(timeout=10)
        print(f"PASS systemd manager commands, offline ({time.monotonic() - started:.2f}s); {args.log}")
    finally:
        if vm.poll() is None:
            vm.terminate()
            try:
                vm.wait(timeout=10)
            except subprocess.TimeoutExpired:
                vm.kill()
                vm.wait()
        os.close(master)


if __name__ == "__main__":
    main()
