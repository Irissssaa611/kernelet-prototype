#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Prepare Linux sources, or publish and restore a prepared Linux build tree.

Only restore into an absent tree. Existing trees always go through Kbuild, so
local Linux source edits cannot be hidden by a cache hit. The manifest binds
configuration, patches and build tools to the boot image and module metadata.
The cache is trusted development-image content, not an untrusted download.
"""

import argparse
import fcntl
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import tempfile
from contextlib import contextmanager
from pathlib import Path
from typing import NamedTuple


ARTIFACTS = (".config", "arch/x86/boot/bzImage", "Module.symvers", "include/config/kernel.release")


def digest(path):
    """Hash a file without loading the build artifact into memory."""
    result = hashlib.sha256()
    with path.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            result.update(chunk)
    return result.hexdigest()


PATCH_STAMP = ".carrier-hooks-patch"


@contextmanager
def tree_lock(tree):
    """Serialize source publication even before the destination exists."""
    tree = tree.resolve()
    tree.parent.mkdir(parents=True, exist_ok=True)
    # Keep the inode stable for waiters across extraction and patching.
    with tree.with_name(f".{tree.name}.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def extract(args):
    """Publish only a complete source tree, preserving any existing work."""
    with tree_lock(args.tree):
        if (args.tree / "Makefile").is_file():
            return
        if args.tree.exists() and any(args.tree.iterdir()):
            raise SystemExit(f"Missing Makefile in nonempty Linux tree {args.tree}. "
                             "Save local edits and retry with a fresh Linux source tree.")
        with tempfile.TemporaryDirectory(dir=args.tree.parent, prefix=".linux-source-") as tmp:
            archive = args.archive
            if not archive.is_file():
                archive = Path(tmp) / "linux.tar.xz"
                subprocess.run(["curl", "-fL", "-o", archive, args.url], check=True)
            source = Path(tmp) / "tree"
            source.mkdir()
            subprocess.run(["tar", "xf", archive, "--strip-components=1", "-C", source], check=True)
            if not (source / "Makefile").is_file():
                raise SystemExit(f"Missing Makefile in {archive}")
            source.rename(args.tree)


class PatchSeries(NamedTuple):
    signature: str
    patches: list


def upstream_entries(data):
    for line in data.decode().splitlines():
        commit, *options = shlex.split(line, comments=True)
        if not re.fullmatch("[0-9a-f]{40}", commit):
            raise SystemExit(f"Expected a full Linux commit ID: {commit}")
        yield commit, options, None


def patch_series(directory):
    """Read the ordered list once, including any per-patch git apply options."""
    manifest = (directory / "series").read_bytes()
    signature = hashlib.sha256(manifest)
    patches = []
    for name in manifest.decode().splitlines():
        data = (directory / name).read_bytes()
        signature.update(hashlib.sha256(data).digest())
        if name.endswith(".patch"):
            patches.append((name, [], data))
            continue
        if not name.endswith(".series"):
            raise SystemExit(f"Expected a local patch or an upstream series: {name}")
        patches.extend(upstream_entries(data))
    return PatchSeries(signature.hexdigest(), patches)


def check_stamp(tree, signature):
    stamp = tree / PATCH_STAMP
    if not stamp.is_file() or stamp.read_text().strip() != signature:
        raise SystemExit(f"Linux patch series mismatch in {tree}. "
                         "Save local edits and retry with a fresh Linux source tree.")


def upstream_diff(history, name, options, tree, env):
    try:
        data = subprocess.check_output([
            "git", "--no-replace-objects", "-C", history, "diff", "--binary", "--unified=3",
            "--no-ext-diff", "--no-textconv", "--no-color", "--src-prefix=a/", "--dst-prefix=b/",
            f"{name}^1", name, "--",
        ], stderr=subprocess.PIPE)
    except subprocess.CalledProcessError as error:
        detail = error.stderr.decode(errors="replace").strip()
        raise SystemExit(f"Cannot extract Linux commit {name} from {history}: {detail}\n"
                         "Set LINUX_HISTORY to a Git repository with the commit and its parent.") from None

    # An empty path selection succeeds even though it applies no changes.
    if not subprocess.check_output(["git", "apply", "--numstat", *options],
                                   cwd=tree, env=env, input=data):
        raise SystemExit(f"No files selected from Linux commit {name}: {options}")
    return data


def apply_series(args):
    with tree_lock(args.tree):
        series = patch_series(args.patches)
        stamp = args.tree / PATCH_STAMP
        if stamp.exists():
            check_stamp(args.tree, series.signature)
            return
        # Resolve and validate all upstream inputs before changing any file.
        env = dict(os.environ, GIT_CEILING_DIRECTORIES=str(args.tree.resolve().parent))
        patches = []
        for name, options, data in series.patches:
            if data is None:
                data = upstream_diff(args.history, name, options, args.tree, env)
            patches.append((name, options, data))

        stamp.write_text("incomplete\n")
        for name, options, data in patches:
            print(f"patch: {name}", flush=True)
            subprocess.run(["git", "apply", "--whitespace=nowarn", *options],
                           cwd=args.tree, env=env, input=data, check=True)
        stamp.write_text(series.signature + "\n")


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
            "patches": patch_series(args.patches).signature,
            "tools": tools, "flags": flags}


def restore(args):
    """Restore a matching cache atomically, or return false for a normal build."""
    with tree_lock(args.tree):
        return restore_locked(args)


def restore_locked(args):
    if args.tree.exists() or not (args.cache / "manifest.json").is_file():
        return False
    manifest = json.loads((args.cache / "manifest.json").read_text())
    if manifest["inputs"] != inputs(args):
        print("linux: cached build does not match; building from source", flush=True)
        return False
    source = args.cache / "tree"
    check_stamp(source, manifest["inputs"]["patches"])
    if any(digest(source / name) != manifest["artifacts"][name] for name in ARTIFACTS):
        raise SystemExit("linux: cached artifacts do not match their manifest")
    args.tree.parent.mkdir(parents=True, exist_ok=True)
    temporary = Path(tempfile.mkdtemp(prefix=".linux-cache-", dir=args.tree.parent))
    try:
        subprocess.run(["cp", "-a", "--reflink=auto", str(source), str(temporary / "tree")], check=True)
        # Keep Make's configuration prerequisites from causing an unnecessary
        # reset on the next build merely because the checkout was copied later.
        (temporary / "tree/.kernelet-config-request").write_text(digest(args.fragment) + "\n")
        (temporary / "tree/.config").touch()
        (temporary / "tree").rename(args.tree)
    finally:
        shutil.rmtree(temporary)
    print(f"linux: restored prepared kernel and module build files from {args.cache}", flush=True)
    return True


def publish(args):
    """Publish a completed build into a new cache directory."""
    request = inputs(args)
    check_stamp(args.tree, request["patches"])
    manifest = {"inputs": request, "artifacts": {name: digest(args.tree / name) for name in ARTIFACTS}}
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
    operations = parser.add_subparsers(dest="operation", required=True)
    unpack = operations.add_parser("extract")
    unpack.add_argument("--tree", type=Path, required=True)
    unpack.add_argument("--archive", type=Path, required=True)
    unpack.add_argument("--url", required=True)
    for name in ("apply", "restore", "publish"):
        command = operations.add_parser(name)
        command.add_argument("--tree", type=Path, required=True)
        command.add_argument("--patches", type=Path, required=True)
        if name == "apply":
            command.add_argument("--history", type=Path, required=True)
        else:
            command.add_argument("--cache", type=Path, required=True)
            command.add_argument("--fragment", type=Path, required=True)
            command.add_argument("--version", required=True)
            command.add_argument("--arch", required=True)
    args = parser.parse_args()
    if args.operation == "extract":
        extract(args)
    elif args.operation == "apply":
        apply_series(args)
    elif args.operation == "publish":
        publish(args)
    elif not restore(args):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
