#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Run AF_VSOCK guest/host tests on one and two vCPUs, including module unload."""
import argparse
import re
from pathlib import Path

from asterinas_run import check_diagnostics, run_asterinas


def present(marker, text):
    """Finds a marker even if a kernel message was printed in the middle of it.

    The launcher and the endovisor share the serial console, so one line of
    kernel output can split a line that a process wrote.
    """
    kernel_line = r"(?:kernelet: [^\n]*\n)?"
    return re.search(kernel_line.join(re.escape(c) for c in marker), text) is not None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--make", default="make")
    parser.add_argument("--build", type=Path, required=True)
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    build = args.build.resolve()
    for cpus in (1, 2):
        run = build / "typedio-vsock" / f"cpu{cpus}"
        guest, host = run_asterinas(args.make, root, run, f"SMP={cpus}",
                        "ASTER_COMMAND=typedio-vsock",
                        f"ASTER_INITRAMFS={build / 'typedio-vsock/guest.cpio'}",
                        f"ASTER_HOST_TEST={build / 'vsock-tools/typedio-vsock-host'}",
                        "ASTER_VSOCK_CID=3")
        combined = guest + host
        for required in ("PASS guest ALL", "PASS host ALL",
                         "PASS guest edge-triggered short read/write/accept",
                         "PASS guest short edge peek and read-shutdown race",
                         "PASS host edge-triggered short read/write/accept", "PASS guest 16 concurrent connections",
                         "PASS guest partial user fault", "PASS guest host peer disappearance",
                         "PASS host open connection teardown", "PASS launcher KLET_KILL with open connection", "PASS guest connection refused"):
            if not present(f"TYPEDIO-VSOCK: {required}", combined):
                raise SystemExit(f"FAIL missing {required!r}: {run}")
        check_diagnostics(combined, run, "TYPEDIO-VSOCK")
        print(f"TYPEDIO-VSOCK: PASS {cpus} vCPUs with clean teardown", flush=True)
    print("TYPEDIO-VSOCK: PASS matrix 1/2 vCPUs and module unload")


if __name__ == "__main__":
    main()
