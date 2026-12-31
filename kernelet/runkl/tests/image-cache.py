#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check Make dependencies and interrupted host archive publication."""
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
from unittest.mock import patch

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / "tools"))
import images
import manager


class ImageCacheTests(unittest.TestCase):
    def test_digest_cache_invalidation(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "archive"
            path.write_bytes(b"original")
            cache = {}
            with patch.object(manager.hashlib, "sha256", wraps=hashlib.sha256) as hashed:
                original = manager.digest(path, cache)
                self.assertEqual(manager.digest(path, cache), original)
                self.assertEqual(hashed.call_count, 1)
                # Persisted manager hashes retain the same invalidation rules.
                cache = json.loads(json.dumps(cache))
                self.assertEqual(manager.digest(path, cache), original)
                self.assertEqual(hashed.call_count, 1)
                timestamp = path.stat().st_mtime_ns
                # Some filesystems update ctime only once per clock tick.
                time.sleep(.02)
                path.write_bytes(b"modified")
                os.utime(path, ns=(timestamp, timestamp))
                self.assertNotEqual(manager.digest(path, cache), original)
                self.assertEqual(hashed.call_count, 2)
                replacement = path.with_suffix(".new")
                replacement.write_bytes(b"original")
                os.utime(replacement, ns=(timestamp, timestamp))
                replacement.replace(path)
                self.assertEqual(manager.digest(path, cache), original)
                self.assertEqual(hashed.call_count, 3)
                path.unlink()
                with self.assertRaises(FileNotFoundError):
                    manager.digest(path, cache)

    def test_archive_checked_once_and_corruption_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            image_id = "sha256:" + "c" * 64
            path = root / (image_id[7:] + ".tar")
            path.write_bytes(b"valid")
            index = {"archives": {image_id: hashlib.sha256(b"valid").hexdigest()}}
            with patch.object(images, "PUBLISHED", root), patch.object(manager, "DIGESTS", {}), \
                    patch.object(images, "container_image", return_value=image_id), \
                    patch.object(manager.hashlib, "sha256", wraps=hashlib.sha256) as hashed:
                self.assertTrue(images.valid(image_id, index))
                images.load({}, image_id, "docker", index, subprocess.DEVNULL)
                self.assertEqual(hashed.call_count, 1)
                timestamp = path.stat().st_mtime_ns
                time.sleep(.02)
                path.write_bytes(b"wrong")
                os.utime(path, ns=(timestamp, timestamp))
                with self.assertRaisesRegex(RuntimeError, "corrupt host archive"):
                    images.load({}, image_id, "docker", index, subprocess.DEVNULL)
                self.assertEqual(hashed.call_count, 2)

    def test_install_dependencies(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory) / "runkl"
            root.mkdir()
            shutil.copy2(HERE.parent / "Makefile", root / "Makefile")
            sources = {
                "host/containerd/containerd-shim-runkl-v2": "usr/bin/containerd-shim-runkl-v2",
                "host/containerd/runc": "usr/libexec/runkl/containerd/runc",
                "build/test/release/runkl": "usr/bin/runkl",
                "build/test/release/runkl-agent": "usr/libexec/runkl/runkl-agent",
                "build/test/release/runkl-sandbox": "usr/libexec/runkl/runkl-sandbox",
                "build/test/release/examples/podman_profile": "opt/runkl/podman_profile",
                "host/examples/podman/containers.conf": "etc/containers/containers.conf.d/90-runkl.conf",
                "host/examples/podman/storage.conf": "etc/containers/storage.conf",
                "host/examples/podman/profile-hook.json": "opt/runkl/podman-hooks/90-profile.json",
                "kernel.image": "usr/libexec/runkl/asterinas.image",
                "../tools/docker/manager-daemon.json": "etc/docker/daemon.json",
            }
            for source in sources:
                path = root / source
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(source)
            def make(*args, success=True):
                result = subprocess.run(["make", "-s", "-j4", "install", "install-profile", "CARGO=true",
                                         "TARGET=test", "TARGET_DIR=build", "IMAGE=kernel.image",
                                         "DESTDIR=" + str(root / "install"), *args], cwd=root,
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, success, result.stdout + result.stderr)
            def installed():
                return {name: (root / "install" / name).stat().st_mtime_ns for name in sources.values()}
            make()
            for source, target in sources.items():
                path = root / "install" / target
                self.assertEqual(path.read_text(), source)
                self.assertEqual(path.stat().st_mode & 0o777, 0o644 if target.endswith(
                    (".image", ".conf", ".json")) else 0o755)
            original = installed()
            make()
            self.assertEqual(installed(), original)
            (root / "build/test/release/runkl-agent").write_text("new agent")
            make()
            self.assertEqual((root / "install/usr/libexec/runkl/runkl-agent").read_text(), "new agent")
            changed = installed()
            self.assertEqual([name for name in original if original[name] != changed[name]],
                             ["usr/libexec/runkl/runkl-agent"])
            # Selecting an older artifact must not retain the newer installation.
            older = root / "older.image"
            older.write_text("older image")
            os.utime(older, ns=(1_000_000_000, 1_000_000_000))
            make("IMAGE=older.image")
            self.assertEqual((root / "install/usr/libexec/runkl/asterinas.image").read_text(), "older image")
            (root / "install/usr/bin/runkl").unlink()
            make()
            self.assertEqual((root / "install/usr/bin/runkl").read_text(), "build/test/release/runkl")
            # A failed compiler must not be hidden by an existing installation.
            make("CARGO=false", success=False)

    def test_image_link_dependencies(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            shutil.copy2(HERE.parents[1] / "Makefile", root / "Makefile")
            # The Makefile includes this fragment by a path relative to itself.
            (root / "typedio").mkdir()
            shutil.copy2(HERE.parents[1] / "typedio/abi.mk", root / "typedio/abi.mk")
            (root / "tools").mkdir()
            (root / "tools/check-image.py").write_text("")
            for name in ("crates.stamp", "Cargo.lock", "linker.lds"):
                (root / name).touch()
            (root / "library.a").write_text("first archive")
            # The compiler is a no-op; the linker copies the selected artifact.
            # This exercises Make's graph without compiling an entire kernel.
            linker = root / "ld"
            linker.write_text('#!/usr/bin/env python3\nimport pathlib, sys\n'
                              'args = sys.argv\n'
                              'pathlib.Path(args[args.index("-o") + 1]).write_bytes(\n'
                              '    pathlib.Path(args[args.index("--whole-archive") + 1]).read_bytes())\n')
            linker.chmod(0o755)
            env = dict(os.environ, PATH=str(root) + os.pathsep + os.environ["PATH"])
            def make(*args, success=True):
                result = subprocess.run(["make", "-s", "image", "CARGO=true", "STATICLIB=library.a",
                                         "CRATES_STAMP=crates.stamp", "CRATES_LOCK=Cargo.lock",
                                         "KLET_LINKER_SCRIPT=linker.lds", *args], cwd=root, env=env,
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode == 0, success, result.stdout + result.stderr)
            image = root / ".build/asterinas.image"
            make()
            original = image.stat().st_mtime_ns
            make()
            self.assertEqual(image.stat().st_mtime_ns, original)
            make("KLET_PANIC=unwind")
            self.assertNotEqual(image.stat().st_mtime_ns, original)
            make()
            (root / "library.a").write_text("updated archive")
            make()
            self.assertEqual(image.read_text(), "updated archive")
            original = image.stat().st_mtime_ns
            (root / "linker.lds").touch()
            make()
            self.assertNotEqual(image.stat().st_mtime_ns, original)
            older = root / "older.a"
            older.write_text("older archive")
            os.utime(older, ns=(1_000_000_000, 1_000_000_000))
            make("STATICLIB=older.a")
            self.assertEqual(image.read_text(), "older archive")
            make()
            self.assertEqual(image.read_text(), "updated archive")
            image.unlink()
            make()
            self.assertEqual(image.read_text(), "updated archive")
            make("CARGO=false", success=False)

    def test_make_dependencies(self):
        with tempfile.TemporaryDirectory(prefix="runkl cache ") as directory:
            root = Path(directory)
            (root / "state").mkdir()
            for name in ("Dockerfile", "script", "README.md"):
                (root / name).touch()
            rule = HERE.parent / "tools/image.mk"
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
