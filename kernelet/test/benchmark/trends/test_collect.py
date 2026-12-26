#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check the settings recorded by the collectors against the QEMU command."""
import os
import shlex
import subprocess
import unittest
from unittest.mock import patch

from collect import NATIVE


class VmSettingsTests(unittest.TestCase):
    def setUp(self):
        # Exercise the defaults even when the parent make has local overrides.
        env = patch.dict(os.environ, {"PATH": os.environ["PATH"]}, clear=True)
        env.start()
        self.addCleanup(env.stop)

    def launch_args(self, *options):
        # Skip the image build and print only the final launch recipe.
        recipe = subprocess.check_output(
            ["make", "-s", "--no-print-directory", "-C", NATIVE["KERNELET"],
             "-n", "-o", "stage-asterinas-workload", "run-asterinas", *options],
            text=True,
        )
        return shlex.split(recipe)

    def test_benchmark_vm(self):
        for name, cpus in (("lmbench/tcp_loopback_bw_128", 1), ("lmbench/mem_copy_bw", 1),
                           ("hackbench/group8_smp8", 8)):
            with self.subTest(name=name):
                settings = NATIVE["benchmark_settings"](name, cpus)
                self.assertEqual(settings["outer_cpu"], "Icelake-Server,-pcid,+x2apic,-la57,+invtsc,-pku")
                self.assertEqual(settings["outer_machine"], "q35,kernel-irqchip=split")
                self.assertEqual(settings["outer_vcpus"], cpus)
                self.assertEqual(settings["outer_memory_mib"], 8192)
                self.assertEqual(settings["memory_mib"], 4096)
                args = self.launch_args(f"BENCHMARK={name}", f"SMP={cpus}")
                self.assertEqual(args[args.index("-cpu") + 1], settings["outer_cpu"])
                self.assertEqual(args[args.index("-machine") + 1], settings["outer_machine"])
                self.assertEqual(args[args.index("-smp") + 1], str(cpus))
                self.assertEqual(args[args.index("-m") + 1], "8G")

    def test_standalone_cpu(self):
        def cpu(**env):
            args = shlex.split(subprocess.check_output(
                ["bash", "tools/qemu_args.sh", "iommu"], cwd=NATIVE["KERNELET"].parent,
                env={**os.environ, "NETDEV": "tap", **env}, text=True,
            ))
            return args[args.index("-cpu") + 1]

        self.assertEqual(cpu(), "Icelake-Server,+x2apic,+vmx")
        for model in (None, "host"):
            with self.subTest(model=model):
                if model:
                    os.environ["QEMU_CPU"] = model
                selected = NATIVE["benchmark_settings"]("lmbench/mem_copy_bw", 1)["outer_cpu"]
                self.assertIn("-pku", selected.split(","))
                self.assertEqual(cpu(BENCHMARK_QEMU_CPU=selected), selected)

    def test_non_benchmark_vm(self):
        args = self.launch_args("BENCHMARK=none", "SMP=1")
        self.assertNotIn("-machine", args)
        self.assertEqual(args[args.index("-smp") + 1], "2")
        self.assertEqual(args[args.index("-m") + 1], "2G")
        self.assertEqual(args[args.index("-cpu") + 1], "host,-la57,-amx-tile,-amx-int8,-amx-bf16,-pku,+invtsc")

class BenchmarkRegressionTests(unittest.TestCase):
    def test_fio_shape_failures_are_workload_errors(self):
        import json
        good = {"jobs": [{"error": 0, "job options": {"rw": "read"},
                           "read": {"bw_bytes": 123000000}}]}
        rule = {"direction": "read"}
        def serial(report):
            return "FIO_RESULT_BEGIN\nkernelet: diagnostic\n" + json.dumps(report) + "\nFIO_RESULT_END\n"
        self.assertEqual(NATIVE["fio_measurement"](rule, serial(good))[0], 123)
        malformed = [None, [], 0, {"jobs": [0]}, {"jobs": []}]
        for key in ("job options", "read"):
            for value in (None, [], 1):
                malformed.append({"jobs": [{**good["jobs"][0], key: value}]})
        malformed.append({**good, "global options": None})
        for rate in (True, 0, -1, 10**400, float("inf"), float("nan")):
            malformed.append({"jobs": [{**good["jobs"][0], "read": {"bw_bytes": rate}}]})
        for report in malformed:
            with self.subTest(report=report), self.assertRaises(ValueError):
                NATIVE["fio_measurement"](rule, serial(report))
        for log in (serial(good) * 2, serial(good).replace("FIO_RESULT_END", "")):
            with self.assertRaises(ValueError):
                NATIVE["fio_measurement"](rule, log)
        for update in ({"error": 1}, {"job options": {"rw": "write"}}):
            with self.assertRaises(ValueError):
                NATIVE["fio_measurement"](rule, serial({"jobs": [{**good["jobs"][0], **update}]}))

    def test_trend_disk_exists_during_run_and_is_removed(self):
        import tempfile
        from pathlib import Path
        import collect
        from types import SimpleNamespace
        for rc in (0, 1):
            with self.subTest(rc=rc), tempfile.TemporaryDirectory() as directory:
                base = Path(directory)
                def format_disk(disk):
                    disk.write_bytes(b"formatted")
                def run(command, **kwargs):
                    self.assertEqual((base / "scratch/ext2.img").read_bytes(), b"formatted")
                    self.assertTrue(any(str(arg).startswith("QEMU_EXTRA=-drive") for arg in command))
                    return SimpleNamespace(returncode=rc)
                globals_ = NATIVE["test_disk"].__wrapped__.__globals__
                with patch.dict(globals_, make_test_disk=format_disk), \
                     patch.dict(collect.NATIVE, benchmark_settings=lambda *args: {}), \
                     patch.object(collect.subprocess, "run", side_effect=run), \
                     patch.object(collect, "values", return_value={"rate": {"value": 1}}):
                    result = collect.measure("kernelet", "fio/read", {}, base / "scratch", base / "logs", [0])
                self.assertEqual(result["status"], "ok" if rc == 0 else "failed")
                self.assertFalse((base / "scratch/ext2.img").exists())

    def test_disk_cleanup_after_format_failure(self):
        import tempfile
        from pathlib import Path
        def fail(disk):
            disk.touch()
            raise OSError("format failed")
        with tempfile.TemporaryDirectory() as directory, \
             patch.dict(NATIVE["test_disk"].__wrapped__.__globals__, make_test_disk=fail):
            with self.assertRaises(OSError), NATIVE["test_disk"](Path(directory)):
                self.fail("format should fail")
            self.assertFalse((Path(directory) / "ext2.img").exists())

    def test_disk_options_preserve_spaces_and_commas(self):
        from pathlib import Path
        disk = Path("/tmp/test run,one/ext2.img")
        command = NATIVE["benchmark_command"]("fio/read", 1, Path("/tmp/run"), Path("/tmp/log"), disk)
        option = next(arg for arg in command if arg.startswith("QEMU_EXTRA="))
        args = shlex.split(option.split("=", 1)[1])
        self.assertEqual(args[1], "if=none,format=raw,id=x0,file=/tmp/test run,,one/ext2.img")
        self.assertEqual(len(args), 4)
        with self.assertRaises(ValueError):
            NATIVE["benchmark_command"]("fio/read", 1, Path("/tmp/$run"), Path("/tmp/log"), disk)

    def test_invocation_aliases_awkward_output_paths(self):
        import tempfile
        from pathlib import Path
        globals_ = NATIVE["test_disk"].__wrapped__.__globals__
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory) / 'spaces,quotes" and $dollars;literal'
            serial = run / "logs/serial.log"
            with patch.dict(globals_, make_test_disk=lambda disk: disk.touch()):
                with NATIVE["benchmark_invocation"]("fio/read", 1, run, serial) as command:
                    values = dict(arg.split("=", 1) for arg in command if "=" in arg)
                    staged = Path(values["ASTER_NATIVE_RUN"])
                    self.assertEqual(staged.resolve(), run.resolve())
                    self.assertTrue((staged / "ext2.img").exists())
                    self.assertNotIn("$", str(staged))
                    Path(values["ASTER_NATIVE_SERIAL"]).write_text("result")
                self.assertEqual(serial.read_text(), "result")
                self.assertFalse(staged.exists())
                self.assertFalse((run / "ext2.img").exists())

    def test_unknown_parser_is_a_workload_error(self):
        with self.assertRaisesRegex(ValueError, "unknown result parser"):
            NATIVE["measurement"]({"result_extraction": {"parser": "typo"}}, "")


if __name__ == "__main__":
    unittest.main()
