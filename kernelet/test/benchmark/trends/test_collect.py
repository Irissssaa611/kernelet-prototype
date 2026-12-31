#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check the settings recorded by the collectors against the QEMU command."""
import io
import json
import os
import runpy
import shlex
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

from collect import NATIVE, measure, plan, specs, values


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
                self.assertEqual(settings["outer_cpu"], "Icelake-Server,-pcid,+x2apic,-la57,+invtsc,-pku,-smap")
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
        for model in (None, "host", "host,+smap"):
            with self.subTest(model=model):
                if model:
                    os.environ["QEMU_CPU"] = model
                selected = NATIVE["benchmark_settings"]("lmbench/mem_copy_bw", 1)["outer_cpu"]
                self.assertIn("-pku", selected.split(","))
                if model:
                    self.assertTrue(selected.startswith(model + ","))
                    self.assertNotIn("-smap", selected.split(","))
                self.assertEqual(cpu(BENCHMARK_QEMU_CPU=selected), selected)

    def test_tmpfs_disks_do_not_need_an_outer_virtio_drive(self):
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            globals_ = NATIVE["benchmark_invocation"].__wrapped__.__globals__
            with patch.dict(globals_, disk_template=lambda kind: run / f"{kind}.img.gz"):
                for name in ("lmbench/mem_mmap_bw", "sqlite/ext2_benchmarks", "fio/ext2_seq_read_bw_direct",
                             "fio/raw_seq_read", "fio/raw_seq_write", "fio/raw_rand_read", "fio/raw_rand_write"):
                    kind = "raw" if name.startswith("fio/raw_") else "ext2"
                    template = run / f"{kind}.img.gz"
                    with self.subTest(name=name), NATIVE["benchmark_invocation"](name, 1, run, run / "serial.log") as cmd:
                        self.assertIn(f"ASTER_DISK_TEMPLATE={template}", cmd)
                        self.assertIn("ASTER_BLOCK=/bench/disk.img", cmd)
                        self.assertIn("ASTER_RAMDISK_MIB=0", cmd)
                        self.assertIn("QEMU_EXTRA=", cmd)
                        self.assertFalse((run / "ext2.img").exists())
                        settings = NATIVE["benchmark_settings"](name, 1)
                        self.assertIn("tmpfs", settings["disk_backend"])
                        self.assertEqual(settings["disk_kind"], kind)
                        self.assertEqual(settings["disk_mib"], 1025 if kind == "raw" else 2048)
            self.assertNotIn("disk_backend", NATIVE["benchmark_settings"]("lmbench/mem_copy_bw", 1))

    def test_standalone_disk_image(self):
        args = shlex.split(subprocess.check_output(
            ["bash", "tools/qemu_args.sh", "normal"], cwd=NATIVE["KERNELET"].parent,
            env={**os.environ, "NETDEV": "tap", "BENCHMARK_DISK_IMAGE": "/tmp/volume/disk.img"}, text=True,
        ))
        self.assertIn("if=none,format=raw,id=x0,file=/tmp/volume/disk.img,cache=writeback", args)
        self.assertFalse(any("intel-iommu" in option for option in args))

    def test_non_benchmark_vm(self):
        args = self.launch_args("BENCHMARK=none", "SMP=1")
        self.assertNotIn("-machine", args)
        self.assertEqual(args[args.index("-smp") + 1], "2")
        self.assertEqual(args[args.index("-m") + 1], "2G")
        self.assertEqual(args[args.index("-cpu") + 1], "host,-la57,-amx-tile,-amx-int8,-amx-bf16,-pku,+invtsc")


class DeviceSuiteTests(unittest.TestCase):
    def test_inventory_and_guest_table(self):
        with tempfile.TemporaryDirectory() as directory:
            record = Path(directory) / "plan.json"
            with patch("collect.machine.capture", return_value={"core_cpus": [2, 4]}):
                plan(record, [])
            job = json.loads(record.read_text())["workloads"]["vsock/stream"]
            self.assertEqual(job["host_cpus"], [2, 4])
            self.assertEqual(len(job["metrics"]), 11)
            self.assertTrue(all(m["higher"] for m in job["metrics"].values()))

            integration = NATIVE["KERNELET"] / "test/integration"
            with patch.object(sys, "path", [str(integration), *sys.path]):
                report = runpy.run_path(str(integration / "bench-typedio-vsock.py"))["report"]
            sizes = (4096, 16384, 65536, 262144, 1048576)
            cases = [(mode, size, 8589934592, rate, 0) for mode, rate in (("source", 120.5), ("sink", 71.5))
                     for size in sizes]
            cases.append(("roundtrip", 64, 12800000, 2.0, 32000.5))
            matrix = "\n".join(f"{mode} peer {size} {count} {9000+i}"
                               for i, (mode, size, count, _, _) in enumerate(cases))
            rows = [f"PASS vsock-bench mode={mode} bytes={count} seconds=1 MiB/s={rate} "
                    f"size={size} fast=1 roundtrips/s={rps}" for mode, size, count, rate, rps in cases]
            table = io.StringIO()
            with patch("subprocess.check_output", return_value=matrix), redirect_stdout(table):
                for invalid in (rows[:-1], rows[::-1]):
                    with self.assertRaises(SystemExit):
                        report("\n".join(invalid), 1, integration)
                report("\n".join(rows), 1, integration)
            log = Path(directory) / "run.log"
            # A raw host result with the opposite direction must be ignored.
            log.write_text(rows[5] + "\n" + table.getvalue())
            results = values(specs("vsock/stream"), log)
            self.assertEqual(set(results), set(job["metrics"]))
            for name, point in results.items():
                expected = 32000.5 if name == "roundtrips_64b" else 120.5 if name.startswith("guest") else 71.5
                self.assertEqual(point["value"], expected)
            log.write_text("\n".join(table.getvalue().splitlines()[:-1]))
            self.assertIn("reason", values(specs("vsock/stream"), log)["roundtrips_64b"])

    def test_paired_controllers(self):
        with tempfile.TemporaryDirectory() as directory:
            run = Path(directory)
            with NATIVE["benchmark_invocation"]("vsock/stream", 1, run, run / "serial.log") as cmd:
                self.assertIn("typedio-vsock-bench", cmd)
                self.assertFalse((run / "ext2.img").exists())
        for system in ("asterinas", "linux"):
            cmd, vm = NATIVE["virtio_vsock_command"](system, 1)
            self.assertEqual(vm["qemu_cpu"], NATIVE["benchmark_settings"]("vsock/stream", 1)["outer_cpu"])
            self.assertIn(f"GUEST={system}", cmd)
            self.assertEqual(cmd[-1].name, "bench-virtio-vsock.sh")
        with tempfile.TemporaryDirectory() as directory, patch("collect.subprocess.run") as launch:
            result = measure("gvisor", "vsock/stream", {}, None, Path(directory), [0, 1])
            launch.assert_not_called()
            self.assertEqual(result["status"], "unsupported")

    def test_gvisor_ext2_mount_follows_the_workload(self):
        with tempfile.TemporaryDirectory() as directory, patch("collect.subprocess.run") as launch, \
             patch.dict(NATIVE, disk_template=lambda kind: Path(directory) / "template.gz"), \
             patch.dict(os.environ, RUNSC_PROBE_OUTCOME="success"):
            launch.return_value.returncode = 0
            for name, uses_ext2 in (("lmbench/ext2_copy_files_bw", True), ("lmbench/mem_mmap_bw", True),
                                    ("sqlite/ext2_benchmarks", True), ("lmbench/ramfs_copy_files_bw", False)):
                result = measure("gvisor", name, {}, None, Path(directory), [0, 1])
                self.assertEqual("--ext2" in launch.call_args.args[0], uses_ext2)
                self.assertEqual("disk_backend" in result["settings"], uses_ext2)
                self.assertEqual("KERNELET_DISK_TEMPLATE" in (launch.call_args.kwargs["env"] or {}), uses_ext2)

    def test_standalone_disk_template(self):
        with tempfile.TemporaryDirectory() as directory, patch.dict(
            NATIVE, disk_template=lambda kind: Path(directory) / f"{kind}.gz",
            linux_baseline=lambda root: root / "linux",
            benchmark_settings=lambda name, cpus: {"outer_cpu": "test"},
        ):
            for system in ("asterinas", "linux"):
                for name, kind in (("fio/raw_rand_write", "raw"), ("lmbench/ext2_copy_files_bw", "ext2")):
                    definitions = specs(name)
                    with patch("collect.subprocess.run") as launch:
                        launch.return_value.returncode = 0
                        result = measure(system, name, definitions, None, Path(directory), [2, 4])
                    env = launch.call_args.kwargs["env"]
                    self.assertEqual(env["KERNELET_DISK_TEMPLATE"], str(Path(directory) / f"{kind}.gz"))
                    self.assertEqual(result["settings"]["disk_backend"], "VirtIO on host tmpfs")
                    self.assertFalse(result["settings"]["iommu"])

    def test_raw_fio_metrics(self):
        with tempfile.TemporaryDirectory() as directory:
            log = Path(directory) / "run.log"
            for direction in ("read", "write"):
                for mode in ("seq", "rand"):
                    name = f"fio/raw_{mode}_{direction}"
                    op = "rand" + direction if mode == "rand" else direction
                    job = {"error": 0, "job options": {"rw": op},
                           direction: {"bw_bytes": 125000000, "iops": 2500, "lat_ns": {"mean": 400000}}}
                    log.write_text("FIO_RESULT_BEGIN\n" + json.dumps({"jobs": [job]}) + "\nFIO_RESULT_END\n")
                    definitions = specs(name)
                    metrics = values(definitions, log)
                    expected = {"iops": 2500, "latency": 400} if mode == "rand" else {"bench_result": 125}
                    self.assertEqual({key: point["value"] for key, point in metrics.items()}, expected)
                    if mode == "rand":
                        self.assertFalse(definitions["latency"]["alert"]["bigger_is_better"])
                    result = measure("gvisor", name, definitions, None, Path(directory), [2, 4])
                    self.assertEqual(result["status"], "unsupported")

    def test_fio_ext2_inventory(self):
        with tempfile.TemporaryDirectory() as directory:
            record = Path(directory) / "plan.json"
            selection = [f"fio/ext2_seq_{direction}_bw{suffix}"
                         for direction in ("read", "write") for suffix in ("", "_direct")]
            with patch("collect.machine.capture", return_value={"core_cpus": [2, 4]}):
                plan(record, selection)
            jobs = json.loads(record.read_text())["workloads"]
            self.assertEqual(set(jobs), set(selection))
            for name, job in jobs.items():
                self.assertEqual(job["metrics"]["bench_result"]["unit"], "MB/s")
                self.assertIn("w/o IOMMU", job["metrics"]["bench_result"]["title"])
                with patch("collect.subprocess.run") as launch:
                    result = measure("gvisor", name, specs(name), None, Path(directory), [2, 4])
                    launch.assert_not_called()
                    self.assertEqual(result["status"], "unsupported")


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
        def fail(disk):
            disk.touch()
            raise OSError("format failed")
        with tempfile.TemporaryDirectory() as directory, \
             patch.dict(NATIVE["test_disk"].__wrapped__.__globals__, make_test_disk=fail):
            with self.assertRaises(OSError), NATIVE["test_disk"](Path(directory)):
                self.fail("format should fail")
            self.assertFalse((Path(directory) / "ext2.img").exists())

    def test_disk_options_preserve_spaces_and_commas(self):
        disk = Path("/tmp/test run,one/ext2.img")
        command = NATIVE["benchmark_command"]("fio/read", 1, Path("/tmp/run"), Path("/tmp/log"), disk)
        option = next(arg for arg in command if arg.startswith("QEMU_EXTRA="))
        args = shlex.split(option.split("=", 1)[1])
        self.assertEqual(args[1], "if=none,format=raw,id=x0,file=/tmp/test run,,one/ext2.img")
        self.assertEqual(len(args), 4)
        with self.assertRaises(ValueError):
            NATIVE["benchmark_command"]("fio/read", 1, Path("/tmp/$run"), Path("/tmp/log"), disk)

    def test_invocation_aliases_awkward_output_paths(self):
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
