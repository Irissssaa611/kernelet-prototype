#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check Make dependencies and interrupted host archive publication."""
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "workflow"))
import images
import manager


class ImageCacheTests(unittest.TestCase):
    def test_make_dependencies(self):
        with tempfile.TemporaryDirectory(prefix="runkl cache ") as directory:
            root = Path(directory)
            (root / "state").mkdir()
            for name in ("Dockerfile", "script", "README.md"):
                (root / name).touch()
            rule = HERE.parent / "workflow/image.mk"
            (root / "Makefile").write_text(f"IMAGE_INPUTS := script\ninclude {rule}\n")
            env = dict(os.environ, IMAGE_STAMP=str(root / "state/built"), DOCKERFILE=str(root / "Dockerfile"),
                       RUNKL_BUILD_IMAGE="touch state/built", MAKEFLAGS="", MAKEOVERRIDES="")
            def make(*args):
                target = str(root / "state/built") if "-q" in args else "image"
                return subprocess.run(["make", "--no-print-directory", *args, target],
                                      cwd=root, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            self.assertEqual(make("-q").returncode, 1)
            self.assertEqual(make().returncode, 0)
            self.assertEqual(make("-q").returncode, 0)
            old = time.time_ns() - 10_000_000_000
            for name in ("Dockerfile", "script", "Makefile", "."):
                os.utime(root / name, ns=(old, old))
            os.utime(root / "state/built", ns=(old + 1_000_000_000, old + 1_000_000_000))
            os.utime(root / "README.md", None)
            self.assertEqual(make("-q").returncode, 0)
            os.utime(root / "script", None)
            self.assertEqual(make("-q").returncode, 1)
            self.assertEqual(make().returncode, 0)
            self.assertEqual(make("-q").returncode, 0)
            (root / "script").unlink()
            self.assertEqual(make("-q").returncode, 2)

    def test_share_cleanup_removes_pid_files(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            runtime = root / "sockets"
            runtime.mkdir()
            (root / "stage").mkdir()
            sock = runtime / "cache.sock"
            sock.touch()
            Path(str(sock) + ".pid").write_text("999999999")
            vm = {"shares": [{"pid": 999999999, "socket": str(sock)}],
                  "share_runtime": str(runtime)}
            with patch.object(manager, "paths", return_value=(root, None, None)):
                manager.stop_shares(vm)
                manager.stop_shares(vm)
            self.assertFalse(runtime.exists())
            self.assertFalse((root / "stage").exists())

    def test_missing_virtiofsd(self):
        with patch.object(manager.shutil, "which", return_value=None), \
                patch.object(manager.os, "access", return_value=False):
            with self.assertRaisesRegex(RuntimeError, "Install virtiofsd"):
                manager.virtiofs_program()

    def test_missing_qemu_device(self):
        with patch.object(manager.shutil, "which", return_value="/usr/libexec/virtiofsd"), \
                patch.object(manager.subprocess, "check_output", return_value="other device"):
            with self.assertRaisesRegex(RuntimeError, "Install QEMU"):
                manager.virtiofs_program()

    def test_failed_guest_mount(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            with patch.object(manager, "paths", return_value=(root, None, None)), \
                    patch.object(manager, "remote", return_value=subprocess.CompletedProcess([], 1)):
                with self.assertRaisesRegex(RuntimeError, "enable CONFIG_VIRTIO_FS"):
                    manager.mount_shares({})
            self.assertTrue((root / "mounts.log").exists())

    def test_legacy_archive_migration_and_ownership(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cache = root / "images"
            cache.mkdir()
            image_id = "sha256:" + "b" * 64
            old = cache / ("b" * 64 + ".tar")
            old.write_bytes(b"legacy archive")
            index = {"archives": {image_id: manager.digest(old)}, "sources": {"file:demo": image_id}}
            (cache / "index.json").write_text(json.dumps(index))
            with patch.object(manager, "CACHE", cache), patch.object(manager, "PUBLISHED", cache / "archives"), \
                    patch.object(manager, "WORK", root / "work"):
                manager.prepare_cache()
                manager.prepare_cache()
                self.assertFalse(old.exists())
                self.assertEqual((cache / "archives" / old.name).read_bytes(), b"legacy archive")
                self.assertEqual(json.loads((cache / "index.json").read_text()), index)
                with patch.object(manager, "WORK", root / "another-work"):
                    with self.assertRaisesRegex(RuntimeError, "Image cache belongs"):
                        manager.prepare_cache()

    def test_failed_export_preserves_archive(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            published, stage = root / "archives", root / "stage"
            published.mkdir()
            stage.mkdir()
            image_id = "sha256:" + "a" * 64
            archive = published / ("a" * 64 + ".tar")
            archive.write_bytes(b"previous image")
            index = {"archives": {image_id: manager.digest(archive)}, "sources": {"file:demo": image_id}}
            original = json.dumps(index)
            def failed_export(vm, command, **kwargs):
                self.assertNotIn("stdin", kwargs)
                (stage / Path(command[4]).name).write_bytes(b"partial export")
                raise subprocess.CalledProcessError(1, command)
            with patch.object(images, "CACHE", root), patch.object(images, "PUBLISHED", published), \
                    patch.object(images, "paths", return_value=(root, None, None)), \
                    patch.object(images, "remote", side_effect=failed_export):
                with self.assertRaises(subprocess.CalledProcessError):
                    images.save({}, image_id, index, subprocess.DEVNULL)
            self.assertEqual(archive.read_bytes(), b"previous image")
            self.assertEqual(json.dumps(index), original)
            self.assertEqual(list(stage.iterdir()), [])
            self.assertEqual(list(root.glob("save-*")), [])

    def test_verified_export_and_mapped_import(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            published, stage = root / "archives", root / "stage"
            published.mkdir()
            stage.mkdir()
            config = json.dumps({"rootfs": {"diff_ids": []}}).encode()
            image_id = "sha256:" + hashlib.sha256(config).hexdigest()
            commands = []
            def remote(vm, command, **kwargs):
                commands.append(command)
                self.assertNotIn("stdin", kwargs)
                if command[:3] == ["docker", "image", "save"]:
                    with tarfile.open(stage / Path(command[4]).name, "w") as archive:
                        for name, data in (("config.json", config),
                                           ("manifest.json", json.dumps([{"Config": "config.json", "Layers": []}]).encode())):
                            entry = tarfile.TarInfo(name)
                            entry.size = len(data)
                            archive.addfile(entry, io.BytesIO(data))
                return subprocess.CompletedProcess(command, 0)
            index = {"archives": {}, "sources": {}}
            with patch.object(images, "CACHE", root), patch.object(images, "PUBLISHED", published), \
                    patch.object(images, "paths", return_value=(root, None, None)), \
                    patch.object(images, "remote", side_effect=remote), \
                    patch.object(images, "container_image", side_effect=[None, image_id]):
                images.save({}, image_id, index, subprocess.DEVNULL)
                self.assertTrue(images.valid(image_id, index))
                images.load({}, image_id, "docker", index, subprocess.DEVNULL)
            self.assertEqual(commands[-1][:3], ["docker", "load", "-i"])
            self.assertEqual(commands[-1][3].parent, manager.CACHE_MOUNT)
            self.assertEqual(list(stage.iterdir()), [])


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print(__doc__)
        print("Usage: image-cache.py")
        sys.exit(0)
    unittest.main()
