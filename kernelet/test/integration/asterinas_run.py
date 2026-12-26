# SPDX-License-Identifier: MPL-2.0
"""Shared execution, console collection and diagnostic checks for native fixtures."""
import os
import subprocess


def run_asterinas(make, root, run, *assignments):
    values = dict(AUTO_TEST="none", BENCHMARK="none", ASTER_RAMDISK_MIB="0",
                  ASTER_BLOCK="", ASTER_MEMORY_MIB="512", ASTER_MEMORY_INITIAL_MIB="256",
                  ASTER_NATIVE_RUN=str(run))
    values.update(arg.split("=", 1) for arg in assignments)
    subprocess.run([make, "-C", str(root), "asterinas",
                    *(f"{key}={value}" for key, value in values.items())], check=True,
                   env={**os.environ, "CARGO_NET_OFFLINE": "true"})
    guest = (run / "serial.log").read_text(errors="replace")
    host = (run / "host-console.log").read_text(errors="replace")
    check_diagnostics(guest + host, run)
    return guest, host


def check_diagnostics(text, run, prefix=None):
    errors = ("panicked at", "Kernel panic", "BUG:", "Oops:", "WARNING:")
    if prefix:
        errors += (f"{prefix}: FAIL",)
    for error in errors:
        if error in text:
            raise SystemExit(f"kernel/test diagnostic {error!r}: {run}")


if __name__ == "__main__":
    import argparse

    argparse.ArgumentParser(description=__doc__).parse_args()
