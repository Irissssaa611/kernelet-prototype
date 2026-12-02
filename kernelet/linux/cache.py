#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Publish or restore the development image's prepared Linux build tree.

Only restore into an absent tree. Existing trees always go through Kbuild, so
local Linux source edits cannot be hidden by a cache hit. The manifest binds
configuration, patches and build tools to the boot image and module metadata.
The cache is trusted development-image content, not an untrusted download.
"""

import argparse
import hashlib
import json
import os
import shlex
import shutil
import subprocess
import tempfile
from pathlib import Path


ARTIFACTS = (".config", "arch/x86/boot/bzImage", "Module.symvers", "include/config/kernel.release")


def digest(path):
    """Hash a file without loading the build artifact into memory."""
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def inputs(args):
    """Describe the source inputs and toolchain used by this build invocation."""
    tools = {}
    for name, default in (("CC", "gcc"), ("HOSTCC", "gcc"), ("LD", "ld")):
        command = os.environ.get(name, default)
        tools[name] = [command, subprocess.check_output(shlex.split(command) + ["--version"], text=True)]
    flags = {key: os.environ.get(key, "") for key in (
        "CROSS_COMPILE", "LLVM", "LLVM_IAS", "KCFLAGS", "KCPPFLAGS", "KAFLAGS",
        "KBUILD_BUILD_USER", "KBUILD_BUILD_HOST", "KBUILD_BUILD_TIMESTAMP",
    )}
    return {"version": args.version, "arch": args.arch, "fragment": digest(args.fragment),
            "patches": {p.name: digest(p) for p in sorted(args.patches.glob("*.patch"))},
            "tools": tools, "flags": flags}


def restore(args):
    """Restore a matching cache atomically, or return false for a normal build."""
    if args.tree.exists() or not (args.cache / "manifest.json").is_file():
        return False
    manifest = json.loads((args.cache / "manifest.json").read_text())
    if manifest["inputs"] != inputs(args):
        print("linux: cached build does not match; building from source", flush=True)
        return False
    source = args.cache / "tree"
    if any(digest(source / name) != manifest["artifacts"][name] for name in ARTIFACTS):
        raise SystemExit("linux: cached artifacts do not match their manifest")
    args.tree.parent.mkdir(parents=True, exist_ok=True)
    temporary = Path(tempfile.mkdtemp(prefix=".linux-cache-", dir=args.tree.parent))
    try:
        subprocess.run(["cp", "-a", "--reflink=auto", str(source), str(temporary / "tree")], check=True)
        # Keep Make's configuration prerequisites from causing an unnecessary
        # reset on the next build merely because the checkout was copied later.
        (temporary / "tree/.carrier-hooks-patch").touch()
        (temporary / "tree/.kernelet-config-request").write_text(digest(args.fragment) + "\n")
        (temporary / "tree/.config").touch()
        (temporary / "tree").rename(args.tree)
    finally:
        shutil.rmtree(temporary)
    print(f"linux: restored prepared kernel and module build files from {args.cache}", flush=True)
    return True


def publish(args):
    """Publish a completed build into a new cache directory."""
    manifest = {"inputs": inputs(args), "artifacts": {name: digest(args.tree / name) for name in ARTIFACTS}}
    if args.cache.exists():
        raise SystemExit(f"Refusing to replace an existing cache: {args.cache}")
    args.cache.parent.mkdir(parents=True, exist_ok=True)
    temporary = Path(tempfile.mkdtemp(prefix=".linux-publish-", dir=args.cache.parent))
    try:
        subprocess.run(["cp", "-a", "--reflink=auto", str(args.tree), str(temporary / "tree")], check=True)
        (temporary / "manifest.json").write_text(json.dumps(manifest, indent=2) + "\n")
        temporary.rename(args.cache)
    finally:
        if temporary.exists():
            shutil.rmtree(temporary)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=("restore", "publish"))
    for name in ("tree", "cache", "fragment", "patches"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--version", required=True)
    parser.add_argument("--arch", required=True)
    args = parser.parse_args()
    if args.operation == "publish":
        publish(args)
    elif not restore(args):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
