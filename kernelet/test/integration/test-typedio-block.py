#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Run destructive TypedIO disk tests on RAM, file and Linux block backends."""
import argparse
from contextlib import contextmanager
import os
from pathlib import Path
import shlex
import sys

from asterinas_run import check_diagnostics, run_asterinas


@contextmanager
def backing_image(run, backend, external):
    """Provides a fresh disposable backing target for each matrix entry."""
    if backend in ("ram", "external"):
        yield [f"ASTER_BLOCK={external if backend == 'external' else ''}",
               f"ASTER_RAMDISK_MIB={64 if backend == 'ram' else 0}"]
        return
    disk = run / "backing.img"
    run.mkdir(parents=True, exist_ok=True)
    try:
        with disk.open("wb") as image:
            image.truncate(64 * 1024 * 1024)
        if backend == "file":
            yield ["ASTER_BLOCK=/typedio-block.img", f"ASTER_BLOCK_IMAGE={disk}"]
        else:
            drive = "if=none,format=raw,id=testdisk,file=" + str(disk).replace(",", ",,")
            yield ["ASTER_BLOCK=/dev/vda", "QEMU_EXTRA=" + shlex.join([
                "-drive", drive, "-device", "virtio-blk-pci,drive=testdisk,logical_block_size=4096,physical_block_size=4096"])]
    finally:
        disk.unlink(missing_ok=True)


def check_results(log, run, readonly):
    required = ["PASS all", "PASS 512-byte subpage I/O", "PASS DMA ranges directions retention and IRQ lifetime",
                "PASS rejection rollback credits cancellation and completion retention",
                "PASS slot limits and closed-queue asynchronous retirement"]
    if readonly:
        required.append("PASS read-only rejection preserves bytes")
    else:
        required.extend(["PASS split BIO byte and segment limits with single completion",
                         "PASS buffered offsets and sizes", "PASS concurrent I/O from four processes",
                         "PASS out-of-range read and write", "PASS ext2 create fsync unmount remount verify"])
        for label, alternatives in (
                ("O_DIRECT", ("PASS O_DIRECT", "SKIP O_DIRECT")),
                ("concurrent O_DIRECT", ("PASS concurrent direct writers", "SKIP concurrent O_DIRECT unsupported")),
                ("frontend barrier", ("PASS atomic staging, flush barrier and IRQ continuation",
                                      "SKIP atomic staging and flush barrier: flush unsupported"))):
            if not any(f"TYPEDIO-BLOCK: {text}" in log for text in alternatives):
                sys.exit(f"missing {label} result: {run}")
    for text in required:
        if f"TYPEDIO-BLOCK: {text}" not in log:
            sys.exit(f"missing result {text!r}: {run}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--make", default="make")
    parser.add_argument("--build", type=Path, required=True)
    parser.add_argument("--block", default=os.environ.get("ASTER_BLOCK", ""),
                        help="disposable outer-Linux disk; default tests RAM, regular file and VirtIO disk")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[2]
    archive = args.build.resolve() / "typedio-block" / "guest.cpio"
    for backend in (("external",) if args.block else ("ram", "file", "block")):
        for cpus in (1, 2):
            for readonly in (0, 1):
                run = args.build.resolve() / "typedio-block" / f"{backend}-cpu{cpus}-ro{readonly}"
                print(f"TYPEDIO-BLOCK: start backend={backend} cpus={cpus} readonly={readonly}", flush=True)
                with backing_image(run, backend, args.block) as backing:
                    log, host = run_asterinas(args.make, root, run,
                        f"SMP={cpus}", f"ASTER_INITRAMFS={archive}",
                        f"ASTER_BLOCK_RO={readonly}", "ASTER_VSOCK_CID=",
                        "ASTER_MEMORY_MIB=256", "ASTER_MEMORY_INITIAL_MIB=256",
                        "ASTER_TYPEDIO_SELFTEST=1", f"ASTER_COMMAND=typedio-block {'readonly' if readonly else 'readwrite'}", *backing)
                check_results(log, run, readonly)
                check_diagnostics(log + host, run, "TYPEDIO-BLOCK")
                print(f"TYPEDIO-BLOCK: PASS backend={backend} cpus={cpus} readonly={readonly} clean teardown", flush=True)
    print("TYPEDIO-BLOCK: PASS backend matrix 1/2 vCPUs readwrite/readonly and module unload")


if __name__ == "__main__":
    main()
