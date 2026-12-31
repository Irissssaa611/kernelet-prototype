#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check Kernelet directory READMEs, script help commands and the TypedIO lockfile."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile


def interpreter(path):
    if not path.is_file():
        return None
    if path.suffix == ".py":
        return sys.executable
    with path.open("rb") as source:
        first = source.readline(128)
    if first.startswith(b"#!") and not first.startswith(b"#!["):
        if b"python" in first:
            return sys.executable
        if b"bash" in first:
            return "bash"
        if b"sh" in first:
            return "sh"
        return str(path)
    return "sh" if path.suffix == ".sh" else None


def registry_crates(lockfile):
    package = re.compile(r'\[\[package\]\]\nname = "([^"]+)"\nversion = "([^"]+)"\nsource = ')
    return set(package.findall(lockfile.read_text()))


def typedio_lock_errors(root):
    # The development image caches the crates of the root lockfile only, and
    # the tests build offline. A version outside that set fails the build there.
    extra = registry_crates(root / "typedio/Cargo.lock") - registry_crates(root.parent / "Cargo.lock")
    return [f"typedio/Cargo.lock: {name} {version} is not in the root Cargo.lock; "
            f"pin it with cargo update --precise" for name, version in sorted(extra)]


def main():
    argparse.ArgumentParser(description=__doc__).parse_args()
    root = Path(__file__).resolve().parents[1]
    files = subprocess.check_output(
        ["git", "-c", f"safe.directory={root.parent}", "ls-files", "-z"], cwd=root
    )
    paths = [root / os.fsdecode(name) for name in files.split(b"\0") if name]
    directories = {
        parent for path in paths for parent in path.parents
        if parent == root or root in parent.parents
    }
    errors = [f"{d.relative_to(root)}/README.md is missing" for d in sorted(directories)
              if not (d / "README.md").is_file()]
    count = 0
    with tempfile.TemporaryDirectory() as work:
        for path in paths:
            runner = interpreter(path)
            if runner is None:
                continue
            count += 1
            try:
                command = [runner] if runner == str(path) else [runner, str(path)]
                run = subprocess.run(
                    [*command, "--help"], cwd=root if runner == str(path) else work,
                    timeout=10, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT, env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
                )
                if run.returncode or b"usage:" not in run.stdout.lower():
                    errors.append(f"{path.relative_to(root)} --help (exit {run.returncode}): {os.fsdecode(run.stdout)}")
            except (OSError, subprocess.TimeoutExpired) as err:
                errors.append(f"{path.relative_to(root)}: {err}")
    errors += typedio_lock_errors(root)
    print(f"Checked {len(directories)} directories, {count} script help commands and the TypedIO lockfile.")
    if errors:
        sys.exit("\n".join(errors))


if __name__ == "__main__":
    main()
