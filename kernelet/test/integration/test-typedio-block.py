#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Run destructive TypedIO disk tests on one and two vCPUs, including teardown."""
import argparse
import os
from pathlib import Path
import subprocess
import sys


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--make", default="make")
    parser.add_argument("--build", type=Path, required=True)
    parser.add_argument("--block", default=os.environ.get("ASTER_BLOCK", ""), help="disposable outer-Linux disk; empty uses RAM disks")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    archive = args.build.resolve() / "typedio-block" / "guest.cpio"
    for cpus in (1, 2):
        for readonly in (0, 1):
            run = args.build.resolve() / "typedio-block" / f"cpu{cpus}-ro{readonly}"
            command = [args.make, "-C", str(root), "asterinas",
                       f"SMP={cpus}", "AUTO_TEST=none", "BENCHMARK=none",
                       f"ASTER_INITRAMFS={archive}", f"ASTER_NATIVE_RUN={run}",
                       f"ASTER_BLOCK={args.block}", f"ASTER_BLOCK_RO={readonly}",
                       f"ASTER_RAMDISK_MIB={0 if args.block else 64}",
                       "ASTER_VSOCK_CID=", "ASTER_MEMORY_MIB=256",
                       "ASTER_MEMORY_INITIAL_MIB=256",
                       f"ASTER_COMMAND=typedio-block {'readonly' if readonly else 'readwrite'}"]
            print(f"TYPEDIO-BLOCK: start cpus={cpus} readonly={readonly}", flush=True)
            subprocess.run(command, check=True, env={**os.environ, "CARGO_NET_OFFLINE": "true"})
            log = (run / "serial.log").read_text(errors="replace")
            required = ["PASS all", "PASS DMA ranges directions retention and IRQ lifetime",
                        "PASS rejection rollback credits cancellation and completion retention",
                        "PASS slot limits and closed-queue asynchronous retirement"]
            if readonly:
                required.append("PASS read-only rejection preserves bytes")
            else:
                required.extend(["PASS buffered offsets and sizes", "PASS concurrent I/O from four processes",
                                 "PASS out-of-range read and write", "PASS ext2 create fsync unmount remount verify"])
                if not any(f"TYPEDIO-BLOCK: {text}" in log for text in ("PASS O_DIRECT", "SKIP O_DIRECT")):
                    sys.exit(f"missing O_DIRECT result: {run}")
            for text in required:
                if f"TYPEDIO-BLOCK: {text}" not in log:
                    sys.exit(f"missing result {text!r}: {run}")
            combined = log + (run / "host-console.log").read_text(errors="replace")
            for error in ("TYPEDIO-BLOCK: FAIL", "panicked at", "Kernel panic", "BUG:", "Oops:", "WARNING:"):
                if error in combined:
                    sys.exit(f"kernel/test diagnostic {error!r}: {run}")
            # run-asterinas.py already requires exit=0, module unload, and INIT done.
            print(f"TYPEDIO-BLOCK: PASS cpus={cpus} readonly={readonly} clean teardown", flush=True)
    print("TYPEDIO-BLOCK: PASS matrix 1/2 vCPUs readwrite/readonly and module unload")


if __name__ == "__main__":
    main()
