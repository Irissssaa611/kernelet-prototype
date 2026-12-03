#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check that the runkl fragment retains the complete shared Linux configuration."""

import sys
from pathlib import Path


def main():
    directory = Path(__file__).resolve().parent
    base = (directory / "config.fragment").read_text()
    runkl = (directory / "runkl.config.fragment").read_text()
    shared = runkl.split("# BEGIN shared config.fragment\n", 1)[1].split(
        "# END shared config.fragment\n", 1
    )[0]
    if shared != base:
        raise SystemExit("Synchronize the marked base section in linux/runkl.config.fragment with linux/config.fragment")


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print('Usage: check-config.py\nCheck that the runkl fragment retains the complete shared Linux configuration.')
        sys.exit(0)
    main()
