#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Run the TypedIO stream benchmark and retain guest results as CSV."""
import argparse
import csv
import os
from pathlib import Path
import re
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--make", default="make")
    parser.add_argument("--build", type=Path, required=True)
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--benchmark", action="store_true",
                        help="use the benchmark Linux configuration and an LTO image, as the comparators do")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    build = args.build.resolve()
    run = build / "typedio-vsock" / f"bench-cpu{args.cpus}"
    # The host peer gets a processor of its own, as the peer of a VirtIO guest has.
    subprocess.run([args.make, "-C", str(root), "asterinas", f"SMP={args.cpus}",
                    f"ASTER_HOST_CPUS={args.cpus + 1}", "AUTO_TEST=none",
                    f"BENCHMARK={'vsock/stream' if args.benchmark else 'none'}",
                    "ASTER_COMMAND=typedio-vsock-bench",
                    f"ASTER_INITRAMFS={build / 'typedio-vsock/bench.cpio'}",
                    f"ASTER_HOST_TEST={build / 'vsock-tools/typedio-vsock-bench-host'}",
                    f"ASTER_HOST_BENCH={build / 'vsock-tools/klet-vsock-bench'}",
                    f"ASTER_NATIVE_RUN={run}", "ASTER_VSOCK_CID=3",
                    "ASTER_RAMDISK_MIB=0", "ASTER_BLOCK=", "ASTER_MEMORY_MIB=512",
                    "ASTER_MEMORY_INITIAL_MIB=256"], check=True,
                   env={**os.environ, "CARGO_NET_OFFLINE": "true"})
    guest = (run / "serial.log").read_text(errors="replace")
    host = (run / "host-console.log").read_text(errors="replace")
    if "PASS guest ALL" not in guest or "PASS host ALL" not in host:
        raise SystemExit(f"FAIL missing benchmark completion: {run}")
    rows = []
    for mode, count, seconds, rate, size, rps in re.findall(
            r"PASS vsock-bench mode=(\w+) bytes=(\d+) seconds=([\d.]+) MiB/s=([\d.]+) size=(\d+) fast=1 roundtrips/s=([\d.]+)", guest):
        rows.append(dict(cpus=args.cpus, direction={"source": "guest-to-host", "sink": "host-to-guest", "roundtrip": "latency"}[mode],
                         size=int(size), bytes=int(count), seconds=float(seconds), mib_s=float(rate), roundtrips_s=float(rps)))
    if len(rows) != 11:
        raise SystemExit(f"FAIL expected 11 guest results, found {len(rows)}: {run}")
    output = run / "results.csv"
    with output.open("w") as f:
        writer = csv.DictWriter(f, fieldnames=list(rows[0]))
        writer.writeheader()
        writer.writerows(rows)
    print("direction          size       MiB/s       roundtrips/s")
    for row in rows:
        print(f"{row['direction']:18} {row['size']:7} {row['mib_s']:11.3f} {row['roundtrips_s']:16.3f}")
    print(f"TYPEDIO-VSOCK-BENCH: PASS results: {output}")


if __name__ == "__main__":
    main()
