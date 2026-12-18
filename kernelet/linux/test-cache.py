#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Exercise cache hits, invalidation and preservation of existing worktrees."""

import argparse
import os
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import cache


class LinuxCacheTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        root = Path(self.temporary.name)
        self.args = argparse.Namespace(tree=root / "built", cache=root / "cache",
                                       fragment=root / "config", patches=root / "patches",
                                       version=Path(__file__).with_name("version").read_text().strip(), arch="x86_64")
        self.args.fragment.write_text("CONFIG_SMP=y\n")
        self.args.patches.mkdir()
        (self.args.patches / "hooks.patch").write_text("patch contents")
        (self.args.patches / "nested").mkdir()
        (self.args.patches / "nested/extra.patch").write_text("second patch")
        self.series = self.args.patches / "series"
        self.series.write_text("hooks.patch\nnested/extra.patch\n")
        for name in cache.ARTIFACTS:
            target = self.args.tree / name
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(name)
        (self.args.tree / cache.PATCH_STAMP).write_text(cache.patch_series(self.args.patches)[0])
        cache.publish(self.args)
        self.args.tree = root / "workspace/linux"

    def test_hit_preserves_cache_and_existing_tree(self):
        self.assertTrue(cache.restore(self.args))
        (self.args.tree / ".config").write_text("local edit")
        self.assertFalse(cache.restore(self.args))
        self.assertEqual((self.args.tree / ".config").read_text(), "local edit")
        self.assertEqual((self.args.cache / "tree/.config").read_text(), ".config")

    def test_changed_config_misses(self):
        self.args.fragment.write_text("CONFIG_SMP=n\n")
        self.assertFalse(cache.restore(self.args))
        self.assertFalse(self.args.tree.exists())

    def test_changed_patch_misses(self):
        (self.args.patches / "hooks.patch").write_text("changed patch")
        self.assertFalse(cache.restore(self.args))

    def test_nested_patch_content_is_an_input(self):
        (self.args.patches / "nested/extra.patch").write_text("changed")
        self.assertFalse(cache.restore(self.args))

    def test_series_order_is_an_input(self):
        self.series.write_text("nested/extra.patch\nhooks.patch\n")
        self.assertFalse(cache.restore(self.args))

    def test_upstream_commit_and_options(self):
        repo = self.args.cache.parent / "history"
        repo.mkdir()

        def git(*args):
            return subprocess.check_output(
                ["git", "-c", "user.name=Test", "-c", "user.email=test@example.org",
                 "-c", "commit.gpgSign=false", *args], cwd=repo, text=True).strip()

        git("init", "-q")
        for text in ("before", "after"):
            for name in ("keep", "skip"):
                (repo / name).write_text(text)
            git("add", "keep", "skip")
            git("commit", "-qm", text)
        commit = git("rev-parse", "HEAD")
        self.series.write_text("linux.series\n")
        upstream = self.args.patches / "linux.series"
        upstream.write_text(f"{commit} --include=keep  # upstream change\n")
        self.args.history = repo
        self.args.tree.mkdir(parents=True)
        for name in ("keep", "skip"):
            (self.args.tree / name).write_text("before")
        cache.apply_series(self.args)
        self.assertEqual((self.args.tree / "keep").read_text(), "after")
        self.assertEqual((self.args.tree / "skip").read_text(), "before")
        self.args.history = repo / "unavailable"
        cache.apply_series(self.args)
        upstream.write_text(git("rev-parse", "HEAD^") + "\n")
        with self.assertRaisesRegex(SystemExit, "fresh Linux source tree"):
            cache.apply_series(self.args)

    def test_missing_parent_leaves_tree_unmodified(self):
        self.args.history = self.args.patches
        self.args.tree.mkdir(parents=True)
        self.series.write_text("hooks.patch\nlinux.series\n")
        (self.args.patches / "linux.series").write_text("0" * 40 + "\n")
        with self.assertRaisesRegex(SystemExit, "LINUX_HISTORY"):
            cache.apply_series(self.args)
        self.assertEqual(list(self.args.tree.iterdir()), [])

    def test_requires_full_commit_id(self):
        self.series.write_text("linux.series\n")
        (self.args.patches / "linux.series").write_text("deadbeef\n")
        with self.assertRaisesRegex(SystemExit, "full Linux commit ID"):
            cache.patch_series(self.args.patches)

    def test_signature_covers_applied_bytes(self):
        tree = self.args.tree
        tree.mkdir(parents=True)
        first = self.args.patches / "hooks.patch"
        second = self.args.patches / "nested/extra.patch"
        first.write_text("--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+middle\n")
        second.write_text("--- a/file\n+++ b/file\n@@ -1 +1 @@\n-middle\n+new\n")
        (tree / "file").write_text("old\n")
        signature = cache.patch_series(self.args.patches)[0]
        run = subprocess.run

        def replace_after_first_apply(*args, **kwargs):
            result = run(*args, **kwargs)
            second.write_text(second.read_text().replace("+new", "+edited"))
            return result

        with patch.object(subprocess, "run", side_effect=replace_after_first_apply):
            cache.apply_series(self.args)
        self.assertEqual((tree / "file").read_text(), "new\n")
        self.assertEqual((tree / cache.PATCH_STAMP).read_text().strip(), signature)
        with self.assertRaisesRegex(SystemExit, "fresh Linux source tree"):
            cache.apply_series(self.args)

    def test_forced_patch_preserves_source_and_rejects_incomplete_tree(self):
        root = Path(__file__).resolve().parents[1]
        source = self.args.cache.parent / "source"
        source.mkdir()
        (source / "Makefile").touch()
        (source / "entry.c").write_text("original\n")
        archive = source.parent / f"linux-{self.args.version}.tar.xz"
        subprocess.run(["tar", "cJf", archive, "-C", source.parent, source.name], check=True)
        self.series.write_text("hooks.patch\n")
        (self.args.patches / "hooks.patch").write_text(
            "--- a/entry.c\n+++ b/entry.c\n@@ -1 +1 @@\n-original\n+kernelet_irq_exit\n")
        tree = self.args.tree
        cmd = ["make", "-B", "patch", f"LINUX_DIR={tree}", f"LINUX_SOURCE_CACHE={source.parent}",
               f"LINUX_PATCH_ARGS=--tree {tree} --patches {self.args.patches}", "MIN_FREE_GB=0"]
        subprocess.run(cmd, cwd=root, check=True)
        edited = "kernelet_irq_exit\nlocal edit\n"
        (tree / "entry.c").write_text(edited)
        subprocess.run(cmd, cwd=root, check=True)
        self.assertEqual((tree / "entry.c").read_text(), edited)
        (tree / "Makefile").unlink()
        result = subprocess.run(cmd, cwd=root, capture_output=True, text=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("nonempty Linux tree", result.stderr)
        self.assertEqual((tree / "entry.c").read_text(), edited)

    def test_unlisted_patch_is_ignored(self):
        (self.args.patches / "unused.patch").write_text("unused")
        self.assertTrue(cache.restore(self.args))

    def test_relative_tree_and_newer_stamp(self):
        root = Path(__file__).resolve().parents[1]
        with tempfile.TemporaryDirectory(dir=root) as tmp:
            tree = Path(tmp).relative_to(root)
            (root / tree / "Makefile").touch()
            stamp = root / tree / cache.PATCH_STAMP
            stamp.write_text(cache.patch_series(root / "linux/patches")[0])
            command = ["make", "patch", f"LINUX_DIR={tree}"]
            before = stamp.stat().st_mtime_ns
            subprocess.run(command, cwd=root, check=True)
            self.assertEqual(before, stamp.stat().st_mtime_ns)
            stamp.write_text("old-hash")
            result = subprocess.run(command, cwd=root, capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("fresh Linux source tree", result.stderr)
            self.assertEqual(stamp.read_text(), "old-hash")

    def test_mismatched_stamp_prevents_publication(self):
        self.args.tree = self.args.cache / "tree"
        self.args.cache = self.args.cache.parent / "new-cache"
        (self.args.tree / cache.PATCH_STAMP).write_text("old-hash")
        with self.assertRaisesRegex(SystemExit, "fresh Linux source tree"):
            cache.publish(self.args)
        self.assertFalse(self.args.cache.exists())

    def test_changed_version_misses(self):
        self.args.version = "6.13"
        self.assertFalse(cache.restore(self.args))

    def test_changed_compiler_flags_miss(self):
        with patch.dict(os.environ, {"KCFLAGS": "-O1"}):
            self.assertFalse(cache.restore(self.args))

    def test_corrupt_artifact_is_rejected(self):
        (self.args.cache / "tree/Module.symvers").write_text("corrupt")
        with self.assertRaises(SystemExit):
            cache.restore(self.args)
        self.assertFalse(self.args.tree.exists())


if __name__ == "__main__":
    unittest.main()
