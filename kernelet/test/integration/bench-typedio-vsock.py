#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Run the TypedIO stream benchmark and retain guest results as CSV."""
import argparse
import csv
import os
from pathlib import Path
import re
import subprocess

from asterinas_run import check_diagnostics, run_asterinas


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--make", default="make")
    parser.add_argument("--build", type=Path, required=True)
    parser.add_argument("--cpus", type=int, default=1)
    parser.add_argument("--benchmark", action="store_true",
                        help="use the benchmark Linux configuration and an LTO image, as the comparators do")
    parser.add_argument("--guest-log", type=Path,
                        help="validate and print an existing VirtIO guest log instead of booting TypedIO")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    build = args.build.resolve()
    if args.guest_log:
        guest = args.guest_log.read_text(errors="replace")
        if "VSOCK-BENCH: PASS guest ALL" not in guest:
            raise SystemExit(f"FAIL missing guest completion: {args.guest_log}")
        report(guest, args.cpus, build)
        return
    run = Path(os.environ.get("VSOCK_BENCH_RUN", build / "typedio-vsock" / f"bench-cpu{args.cpus}"))
    # Allow one extra VM vCPU for the host peer; threads are not pinned.
    guest, host = run_asterinas(args.make, root, run, f"SMP={args.cpus}",
                    f"ASTER_HOST_CPUS={args.cpus + 1}",
                    f"BENCHMARK={'vsock/stream' if args.benchmark else 'none'}",
                    "ASTER_COMMAND=typedio-vsock-bench",
                    f"ASTER_INITRAMFS={build / 'typedio-vsock/bench.cpio'}",
                    f"ASTER_HOST_TEST={build / 'vsock-tools/typedio-vsock-bench-host'}",
                    f"ASTER_HOST_BENCH={build / 'vsock-tools/klet-vsock-bench'}",
                    "ASTER_VSOCK_CID=3")
    if "PASS guest ALL" not in guest or "PASS host ALL" not in host:
        raise SystemExit(f"FAIL missing benchmark completion: {run}")
    check_diagnostics(guest + host, run, "TYPEDIO-VSOCK-BENCH")
    report(guest, args.cpus, build, run / "results.csv")


def report(guest, cpus, build, output=None):
    """Check the guest rows against the shared matrix before reporting either transport."""
    directions = {"source": "guest-to-host", "sink": "host-to-guest", "roundtrip": "latency"}
    rows = []
    for mode, count, seconds, rate, size, rps in re.findall(
            r"PASS vsock-bench mode=(\w+) bytes=(\d+) seconds=([\d.]+) MiB/s=([\d.]+) size=(\d+) fast=1 roundtrips/s=([\d.]+)", guest):
        rows.append(dict(cpus=cpus, direction=directions[mode],
                         size=int(size), bytes=int(count), seconds=float(seconds), mib_s=float(rate), roundtrips_s=float(rps)))
    matrix = subprocess.check_output([build / "vsock-tools/vsock_bench", "--matrix"], text=True).splitlines()
    expected = [(line.split()[0], int(line.split()[2]), int(line.split()[3])) for line in matrix]
    if [(row["direction"], row["size"], row["bytes"]) for row in rows] != [
            (directions[mode], size, count) for mode, size, count in expected]:
        raise SystemExit("FAIL guest results do not match benchmark matrix")
    if output:
        with output.open("w") as f:
            writer = csv.DictWriter(f, fieldnames=list(rows[0]))
            writer.writeheader()
            writer.writerows(rows)
    print("direction          size       MiB/s       roundtrips/s")
    for row in rows:
        print(f"{row['direction']:18} {row['size']:7} {row['mib_s']:11.3f} {row['roundtrips_s']:16.3f}")
    if output:
        print(f"TYPEDIO-VSOCK-BENCH: PASS results: {output}")


if __name__ == "__main__":
    main()
