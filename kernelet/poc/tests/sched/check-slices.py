#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check carrier grant accounting per boot and coverage across preemption modes."""

import argparse
from collections import Counter
from pathlib import Path


FIELDS = {"guard", "irq", "guard_return", "irq_return", "service", "expired", "revoked", "timer"}
PREFIX = "kernelet: slices "


def report(path, enabled):
    lines = [line for line in path.read_text(errors="replace").splitlines() if PREFIX in line]
    if len(lines) != 1 or not lines[0].startswith(PREFIX):
        raise SystemExit(f"{path}: expected one slice report")
    print(lines[0])
    counts = {}
    for item in lines[0][len(PREFIX):].split():
        key, _, value = item.partition("=")
        if key in counts or not value.isascii() or not value.isdigit():
            raise SystemExit(f"{path}: invalid slice counter {item}")
        counts[key] = int(value)
    if counts.keys() != FIELDS:
        raise SystemExit(f"{path}: unexpected or missing counters {counts.keys() ^ FIELDS}")
    grants = counts["guard"] + counts["irq"]
    retired = (counts["guard_return"] + counts["irq_return"] + counts["service"]
               + counts["expired"] + counts["revoked"])
    if (bool(grants) != enabled or grants != retired or counts["timer"] > counts["expired"]
            or counts["guard_return"] > counts["guard"] or counts["irq_return"] > counts["irq"]):
        raise SystemExit(f"{path}: inconsistent slice counts")
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--enabled", type=int, choices=(0, 1), required=True)
    parser.add_argument("logs", type=Path, nargs="+")
    args = parser.parse_args()
    totals = Counter()
    for log in args.logs:
        totals.update(report(log, args.enabled))
    for event in ("guard_return", "irq_return", "service", "timer"):
        if args.enabled and not totals[event]:
            raise SystemExit(f"No {event} observed across the preemption modes")


if __name__ == "__main__":
    main()
