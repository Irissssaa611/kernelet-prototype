#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Native regressions for the TypedIO build and test drivers (no QEMU)."""
import os
from pathlib import Path
import runpy
import shlex
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
USERSPACE = ROOT / "endovisor/userspace"
FLAGS = runpy.run_path(str(ROOT / "tools/typedio-rustflags.py"))
BLOCK = runpy.run_path(str(Path(__file__).with_name("test-typedio-block.py")))


class ToolTests(unittest.TestCase):
    def test_cid_bounds(self):
        with tempfile.TemporaryDirectory() as directory:
            stage = Path(directory) / "stage"
            (stage / "modules").mkdir(parents=True)
            archive = stage / "guest.cpio"
            archive.touch()
            for cid, valid in ((0, True), (2, False), (3, True),
                               (0xfffffffe, True), (0xffffffff, False)):
                with self.subTest(cid=cid):
                    result = subprocess.run([sys.executable, ROOT / "tools/asterinas/run-asterinas.py",
                        "configure", stage / "asterinas.conf", archive], capture_output=True, text=True,
                        env={"PATH": os.environ["PATH"], "ASTER_MEMORY_MIB": "256", "ASTER_VSOCK_CID": str(cid)})
                    self.assertEqual(result.returncode == 0, valid, result.stderr)
                    if not valid:
                        self.assertIn("ASTER_VSOCK_CID", result.stderr)

    def test_block_fixture_enables_kernel_selftest(self):
        calls = []
        # Stop at result checking after capturing the first writable launch.
        def launch(*args):
            calls.append(args)
            return "", ""
        with tempfile.TemporaryDirectory() as directory, \
                mock.patch.object(sys, "argv", ["test-typedio-block.py", "--build", directory]), \
                mock.patch.dict(BLOCK["main"].__globals__, {
                    "run_asterinas": launch,
                    "check_results": mock.Mock(side_effect=RuntimeError("captured")),
                }):
            with self.assertRaisesRegex(RuntimeError, "captured"):
                BLOCK["main"]()
        self.assertIn("ASTER_TYPEDIO_SELFTEST=1", calls[0])
        self.assertIn("ASTER_COMMAND=typedio-block readwrite", calls[0])

    def test_selftest_precedes_kernel_argument_separator(self):
        with tempfile.TemporaryDirectory() as directory:
            stage = Path(directory)
            (stage / "modules").mkdir()
            archive = stage / "guest.cpio"
            archive.touch()
            config = stage / "asterinas.conf"
            subprocess.run([sys.executable, ROOT / "tools/asterinas/run-asterinas.py",
                "configure", config, archive], check=True, capture_output=True,
                env={"PATH": os.environ["PATH"], "ASTER_MEMORY_MIB": "256",
                     "ASTER_TYPEDIO_SELFTEST": "1", "ASTER_COMMAND": "typedio-block readwrite"})
            text = config.read_text()
            self.assertLess(text.index("typedio.selftest"), text.index(" -- "))

    def test_default_benchmark_cpus(self):
        output = subprocess.check_output(["make", "-sn", "-C", ROOT,
            "-o", "typedio-vsock-bench-archive", "typedio-vsock-bench", "SMP="], text=True)
        args = shlex.split(output)
        self.assertEqual(args[args.index("--cpus") + 1], "1")

    def test_clean_and_header_dependencies(self):
        with tempfile.TemporaryDirectory() as directory:
            subprocess.run(["make", "-s", "-C", USERSPACE, f"OUT={directory}"], check=True)
            output = subprocess.check_output(["make", "-sn", "-C", USERSPACE,
                f"OUT={directory}", "-W", "klet_vsock.h", f"{directory}/typedio-vsock-host"], text=True)
            self.assertIn("-DTEST_HOST", output)
            subprocess.run(["make", "-s", "-C", USERSPACE, f"OUT={directory}", "clean"], check=True)
            self.assertEqual(list(Path(directory).iterdir()), [])

    def test_invalid_guest_fails_before_work(self):
        script = USERSPACE / "bench-virtio-vsock.sh"
        for env, args in (({"GUEST": "Linux"}, []), ({}, ["GUEST=linux"])):
            with self.subTest(env=env, args=args):
                result = subprocess.run(["/bin/bash", script, *args], capture_output=True,
                                        env={"PATH": "/does-not-exist", **env})
                self.assertEqual(result.returncode, 2)
                self.assertNotIn(b"command not found", result.stderr)

    def test_linux_failure_prints_console(self):
        with tempfile.TemporaryDirectory() as directory:
            repo = Path(directory)
            script = repo / "kernelet/endovisor/userspace/bench-virtio-vsock.sh"
            script.parent.mkdir(parents=True)
            shutil.copyfile(USERSPACE / script.name, script)
            linux = repo / "linux"
            (linux / "arch/x86/boot").mkdir(parents=True)
            (linux / "arch/x86/boot/bzImage").touch()
            modules = linux / "net/vmw_vsock"
            modules.mkdir(parents=True)
            for name in ("vsock", "vmw_vsock_virtio_transport_common", "vmw_vsock_virtio_transport"):
                (modules / f"{name}.ko").touch()
            tools = repo / "kernelet/.build/vsock-tools"
            tools.mkdir(parents=True)
            def executable(path, text):
                path.write_text("#!/bin/bash\n" + text)
                path.chmod(0o755)
            for name in ("vsock_bench", "vsock-host-bench", "typedio-vsock-bench-guest"):
                executable(tools / name, 'if [[ $1 == --matrix ]]; then echo "source sink 4096 8192 9000"; else echo "READY vsock-bench"; fi\n')
            commands = repo / "bin"
            commands.mkdir()
            executable(commands / "make", "exit 0\n")
            executable(commands / "timeout", 'for arg in "$@"; do if [[ $arg == file:* ]]; then echo "guest diagnostic preserved" > "${arg#file:}"; fi; done\nexit 124\n')
            result = subprocess.run(["/bin/bash", script], capture_output=True, text=True,
                env={**os.environ, "PATH": f"{commands}:{os.environ['PATH']}",
                     "GUEST": "linux", "BENCHMARK_LINUX_DIR": str(linux)})
            self.assertEqual(result.returncode, 124, result.stderr)
            self.assertIn("guest diagnostic preserved", result.stdout)
            self.assertIn("console:", result.stderr)

    def test_block_coverage_cannot_disappear(self):
        lines = ["PASS all", "PASS 512-byte subpage I/O",
                 "PASS split BIO byte and segment limits with single completion", "PASS DMA ranges directions retention and IRQ lifetime",
                 "PASS rejection rollback credits cancellation and completion retention",
                 "PASS slot limits and closed-queue asynchronous retirement",
                 "PASS buffered offsets and sizes", "PASS concurrent I/O from four processes",
                 "PASS out-of-range read and write", "PASS ext2 create fsync unmount remount verify",
                 "PASS atomic staging, flush barrier and IRQ continuation", "PASS O_DIRECT",
                 "SKIP concurrent O_DIRECT unsupported"]
        log = "\n".join("TYPEDIO-BLOCK: " + line for line in lines)
        BLOCK["check_results"](log, "test", False)
        BLOCK["check_results"](log.replace("PASS atomic staging, flush barrier and IRQ continuation",
            "SKIP atomic staging and flush barrier: flush unsupported"), "test", False)
        for line in lines[-3:]:
            with self.subTest(line=line), self.assertRaises(SystemExit):
                BLOCK["check_results"](log.replace("TYPEDIO-BLOCK: " + line, ""), "test", False)

    def test_backing_images_are_fresh_and_removed(self):
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            for backend in ("file", "block"):
                with BLOCK["backing_image"](run, backend, "") as args:
                    self.assertEqual((run / "backing.img").stat().st_size, 64 << 20)
                    self.assertTrue(any(arg.startswith("ASTER_BLOCK=") for arg in args))
                self.assertFalse((run / "backing.img").exists())

    def test_hardening_selection_and_codegen(self):
        self.assertEqual(FLAGS["flags_for"]("# CONFIG_X86_KERNEL_IBT is not set\n"), {})
        with tempfile.TemporaryDirectory() as directory:
            directory = Path(directory)
            config = directory / "config"
            source = directory / "probe.rs"
            source.write_text(FLAGS["PROBE"])
            protections = {
                "CONFIG_X86_KERNEL_IBT": "endbr64",
                "CONFIG_MITIGATION_RETPOLINE": "__x86_indirect_thunk_",
                "CONFIG_MITIGATION_RETHUNK": "__x86_return_thunk",
                "CONFIG_MITIGATION_SLS": "int3",
            }
            for key, instruction in protections.items():
                with self.subTest(key=key):
                    config.write_text(f"{key}=y\n")
                    flags = subprocess.check_output([sys.executable, ROOT / "tools/typedio-rustflags.py", config], text=True).split()
                    subprocess.run(["rustc", "--edition=2024", "--crate-type=lib",
                        "--target=x86_64-unknown-none", "--emit=obj", "-Cpanic=abort",
                        *flags, source, "-o", directory / "probe.o"], check=True, capture_output=True)
                    assembly = subprocess.check_output(["objdump", "-dr", directory / "probe.o"], text=True)
                    self.assertIn(instruction, assembly)
            config.write_text("CONFIG_X86_KERNEL_IBT=y\n")
            result = subprocess.run([sys.executable, ROOT / "tools/typedio-rustflags.py", config,
                "--rustc", "/bin/false"], capture_output=True, text=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("cannot provide Linux protections CONFIG_X86_KERNEL_IBT", result.stderr)
            config.write_text("# CONFIG_X86_KERNEL_IBT is not set\n")
            self.assertEqual(subprocess.check_output([sys.executable, ROOT / "tools/typedio-rustflags.py",
                config, "--rustc", "/bin/false"], text=True), "\n")


if __name__ == "__main__":
    unittest.main()
