#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Append a run and its dashboard together, retrying concurrent appends."""
import argparse
import json
import shutil
import subprocess
import tempfile
import time
from pathlib import Path

from build import build


def publish(remote, record):
    run = json.loads(record.read_text())
    run_id = str(run["id"])
    if not run_id.isdecimal():
        raise ValueError("Expected a numeric Actions run ID")
    branch = "refs/heads/benchmark-data"
    for attempt in range(8):
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)

            def git(*args, check=True):
                return subprocess.run(["git", *args], cwd=root, check=check)

            git("init", "--quiet")
            git("remote", "add", "origin", remote)
            ref = git("ls-remote", "--exit-code", "--heads", "origin", branch, check=False)
            if ref.returncode == 0:
                git("fetch", "--depth=1", "origin", branch)
                git("checkout", "--quiet", "--detach", "FETCH_HEAD")
            elif ref.returncode != 2:
                ref.check_returncode()

            destination = root / "runs" / f"{run_id}.json"
            if destination.exists():
                existing = json.loads(destination.read_text())
                if existing["sha"] != run["sha"]:
                    raise ValueError("Run ID belongs to another revision")
                if existing["attempt"] >= run["attempt"]:
                    return

            destination.parent.mkdir(exist_ok=True)
            shutil.copyfile(record, destination)
            build(root, root / "site")
            git("add", "site", "runs")
            git("-c", "user.name=github-actions[bot]", "-c",
                "user.email=41898282+github-actions[bot]@users.noreply.github.com",
                "commit", "--quiet", "-m", f"Record benchmark run {run_id}, attempt {run['attempt']}")
            if git("push", "origin", f"HEAD:{branch}", check=False).returncode == 0:
                return
        time.sleep(attempt + 1)
    raise RuntimeError("Could not append the benchmark run after eight push attempts")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("remote")
    parser.add_argument("record", type=Path)
    args = parser.parse_args()
    publish(args.remote, args.record.resolve())
