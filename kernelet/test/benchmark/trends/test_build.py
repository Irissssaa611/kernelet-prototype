#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check branch isolation and compatibility of the generated benchmark site."""
import copy
import json
import tempfile
import unittest
from pathlib import Path

from build import branch_path, build
from systems import SYSTEMS


class BuildTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.history = Path(temporary.name) / "history"
        (self.history / "runs").mkdir(parents=True)
        self.site = self.history / "site"

    def record(self, run_id, branch, workload="lmbench/process_getppid_lat"):
        run = {
            "schema": 1, "id": str(run_id), "attempt": 1,
            "time": f"2026-12-{run_id:02d}T00:00:00+00:00",
            "sha": str(run_id) * 40, "trigger": "workflow_dispatch",
            "branch": branch, "repository": "TongmingLAIC/kernelet",
            "environment": {"arch": "x86_64"}, "systems": SYSTEMS,
            "workloads": {workload: {
                "metrics": {"latency": {"title": "Latency", "unit": "ns",
                                        "higher": False, "definition": "definition"}},
                "input": "input",
                "systems": {system: {"status": "ok", "metrics": {
                    "latency": {"value": run_id}}} for system in SYSTEMS},
            }},
        }
        (self.history / "runs" / f"{run_id}.json").write_text(json.dumps(run))

    def index(self, path):
        return json.loads((path / "index.json").read_text())

    def assert_dashboard(self, path, branch, run_ids):
        index = self.index(path)
        self.assertEqual(index["branch"], branch)
        self.assertEqual([run["id"] for run in index["runs"]], run_ids)
        self.assertTrue((path / "index.html").is_file())
        self.assertTrue((path / "trends/index.html").is_file())
        self.assertTrue((path / "summary.js").is_file())
        self.assertEqual(sorted(record.stem for record in (path / "runs").glob("*.json")), run_ids)
        for name, workload in index["workloads"].items():
            metric_ids = {run_id for run_id in run_ids if name in json.loads(
                (self.history / "runs" / f"{run_id}.json").read_text())["workloads"]}
            series = json.loads((path / "workloads" / workload["file"]).read_text())
            for metric in series.values():
                self.assertEqual(set(metric), metric_ids)
                for run_id, points in metric.items():
                    self.assertEqual(points["kernelet"]["value"], int(run_id))

    def test_root_and_named_dashboards_isolate_branch_records(self):
        self.record(1, "main")
        self.record(2, "feature")
        self.record(3, "main")
        self.record(4, "feature", "branch-only/workload")
        build(self.history, self.site)
        self.assert_dashboard(self.site, "main", ["1", "3"])
        self.assert_dashboard(self.site / "main", "main", ["1", "3"])
        self.assertEqual(self.index(self.site), self.index(self.site / "main"))
        self.assert_dashboard(self.site / "feature", "feature", ["2", "4"])
        self.assertNotIn("branch-only/workload", self.index(self.site)["workloads"])
        self.assertFalse((self.site / "runs/2.json").exists())
        self.assertFalse((self.site / "feature/runs/1.json").exists())

    def test_rebuild_migrates_mixed_history_and_preserves_other_branches(self):
        self.record(1, "main")
        self.record(2, "feature")
        build(self.history, self.site)
        # Simulate files left by the old publisher, which mixed all branches.
        (self.site / "runs/2.json").write_text("{}")
        (self.site / "workloads/stale.json").write_text("{}")
        self.record(3, "feature")
        build(self.history, self.site)
        self.assert_dashboard(self.site, "main", ["1"])
        self.assert_dashboard(self.site / "feature", "feature", ["2", "3"])
        self.assertFalse((self.site / "runs/2.json").exists())
        self.assertFalse((self.site / "workloads/stale.json").exists())
        self.assertEqual(len(list((self.history / "runs").glob("*.json"))), 3)

    def test_dashboard_omits_hidden_workloads_and_keeps_raw_history(self):
        visible = "lmbench/process_getppid_lat"
        hidden = (
            "lmbench/tcp_loopback_connect_lat",
            "boot/boot_lat",
            "hackbench/group8_smp1",
            "schbench/smp1",
            "sysbench/cpu_lat",
        )
        self.record(1, "main")
        self.record(2, "feature", hidden[-1])
        record_path = self.history / "runs/1.json"
        record = json.loads(record_path.read_text())
        for name in hidden:
            record["workloads"][name] = record["workloads"][visible]
        record["inventory"] = {name: "eligible" for name in record["workloads"]}
        original = json.dumps(record)
        record_path.write_text(original)

        build(self.history, self.site)
        for site in (self.site, self.site / "main"):
            index = self.index(site)
            self.assertEqual(set(index["workloads"]), {visible})
            self.assertEqual(index["runs"][0]["suites"]["lmbench"]["shared"], 1)
            self.assertEqual(index["runs"][0]["measured"], len(SYSTEMS))
            self.assertEqual(index["runs"][0]["expected"], len(SYSTEMS))
            published = json.loads((site / "runs/1.json").read_text())
            self.assertEqual(set(published["workloads"]), {visible})
            self.assertEqual(set(published["inventory"]), {visible})
            self.assertEqual(len(list((site / "workloads").glob("*.json"))), 1)
        self.assertEqual(self.index(self.site / "feature")["workloads"], {})
        self.assertEqual(record_path.read_text(), original)

    def test_lmbench_mean_weights_workloads_and_only_counts_shared_metrics(self):
        self.record(1, "main", "lmbench/first")
        path = self.history / "runs/1.json"
        run = json.loads(path.read_text())
        jobs = run["workloads"]
        first = jobs["lmbench/first"]
        jobs["lmbench/second"] = copy.deepcopy(first)
        # First workload scores 4x for latency and 1x for throughput.
        # Its mean is 2x. The second workload scores 1x, giving sqrt(2).
        first["metrics"]["bandwidth"] = dict(first["metrics"]["latency"], higher=True)
        for result in first["systems"].values():
            result["metrics"]["bandwidth"] = {"value": 1}
        first["systems"]["linux"]["metrics"]["latency"]["value"] = 4
        first["systems"]["kernelet"]["status"] = "partial"
        jobs["lmbench/missing"] = copy.deepcopy(first)
        jobs["lmbench/missing"]["systems"]["gvisor"]["status"] = "failed"
        jobs["sqlite/other"] = copy.deepcopy(first)
        path.write_text(json.dumps(run))

        build(self.history, self.site)
        suites = self.index(self.site)["runs"][0]["suites"]
        suite = suites["lmbench"]
        self.assertEqual((suite["workloadCount"], suite["shared"], suite["metricCount"]), (2, 3, 5))
        self.assertAlmostEqual(suite["scores"]["kernelet"], 2 ** 0.5)
        self.assertEqual(suite["scores"]["linux"], 1)
        self.assertEqual(suites["sqlite"]["scores"]["kernelet"], 2)

    def test_lmbench_groups_partition_the_visible_workloads(self):
        self.record(1, "main")
        path = self.history / "runs/1.json"
        run = json.loads(path.read_text())
        jobs = run["workloads"]
        base = jobs["lmbench/process_getppid_lat"]
        for name in ("ext2_copy_files_bw", "mem_mmap_bw", "mem_mmap_lat", "mem_pagefault_lat",
                     "signal_prot_lat", "vfs_read_pagecache_bw"):
            job = jobs["lmbench/" + name] = copy.deepcopy(base)
            job["systems"]["linux"]["metrics"]["latency"]["value"] = 4
        jobs["lmbench/ext2_copy_files_bw"]["systems"]["gvisor"]["status"] = "failed"
        jobs["lmbench/tcp_loopback_connect_lat"] = copy.deepcopy(base)
        jobs["sqlite/ext2_benchmarks"] = copy.deepcopy(base)
        path.write_text(json.dumps(run))

        build(self.history, self.site)
        index = self.index(self.site)
        entry = index["runs"][0]
        scores = entry["suites"]
        self.assertEqual((entry["measured"], entry["expected"]), (32, 32))
        self.assertEqual(len(index["workloads"]), 8)
        self.assertEqual(scores["lmbench"]["workloadCount"], 6)
        self.assertAlmostEqual(scores["lmbench"]["scores"]["kernelet"], 4 ** (5 / 6))
        ext2 = scores["lmbench-ext2"]
        self.assertEqual((ext2["shared"], ext2["metricCount"]), (5, 6))
        self.assertAlmostEqual(ext2["scores"]["kernelet"], 4)
        other = scores["lmbench-no-ext2"]
        self.assertEqual((other["workloadCount"], other["scores"]["kernelet"]), (1, 1))
        self.assertEqual(index["workloads"]["lmbench/signal_prot_lat"]["group"], "lmbench-ext2")
        self.assertEqual(scores["sqlite"], scores["sqlite-ext2"])
        self.assertEqual(scores["sqlite-no-ext2"]["scores"], dict.fromkeys(SYSTEMS))

    def test_sqlite_groups_split_ext2_and_ramfs_without_double_counting(self):
        self.record(1, "main", "sqlite/ramfs_benchmarks")
        path = self.history / "runs/1.json"
        run = json.loads(path.read_text())
        jobs = run["workloads"]
        ext2 = jobs["sqlite/ext2_benchmarks"] = copy.deepcopy(jobs["sqlite/ramfs_benchmarks"])
        ext2["systems"]["linux"]["metrics"]["latency"]["value"] = 4
        path.write_text(json.dumps(run))

        build(self.history, self.site)
        index = self.index(self.site)
        entry = index["runs"][0]
        self.assertEqual((entry["measured"], entry["expected"]), (8, 8))
        self.assertEqual(index["workloads"]["sqlite/ext2_benchmarks"]["group"], "sqlite-ext2")
        self.assertEqual(index["workloads"]["sqlite/ramfs_benchmarks"]["group"], "sqlite-no-ext2")
        scores = entry["suites"]
        self.assertAlmostEqual(scores["sqlite"]["scores"]["kernelet"], 2)
        self.assertAlmostEqual(scores["sqlite-ext2"]["scores"]["kernelet"], 4)
        self.assertEqual(scores["sqlite-no-ext2"]["scores"]["kernelet"], 1)

    def test_sqlite_other_storage_only_counts_toward_the_suite_mean(self):
        self.record(1, "main", "sqlite/other_benchmarks")
        build(self.history, self.site)
        index = self.index(self.site)
        scores = index["runs"][0]["suites"]
        self.assertNotIn("group", index["workloads"]["sqlite/other_benchmarks"])
        self.assertEqual(scores["sqlite"]["workloadCount"], 1)
        self.assertEqual(scores["sqlite-ext2"]["metricCount"], 0)
        self.assertEqual(scores["sqlite-no-ext2"]["metricCount"], 0)

    def test_lmbench_history_without_ext2_keeps_the_original_mean(self):
        self.record(1, "main")
        build(self.history, self.site)
        scores = self.index(self.site)["runs"][0]["suites"]
        self.assertEqual(scores["lmbench"], scores["lmbench-no-ext2"])
        self.assertEqual(scores["lmbench-ext2"]["metricCount"], 0)
        self.assertEqual(scores["lmbench-ext2"]["scores"], dict.fromkeys(SYSTEMS))

    def test_fio_splits_raw_and_ext2_for_the_three_vms(self):
        self.record(1, "main", "fio/ext2_seq_read_bw")
        path = self.history / "runs/1.json"
        run = json.loads(path.read_text())
        jobs = run["workloads"]
        ext2 = jobs["fio/ext2_seq_read_bw"]
        del ext2["systems"]["gvisor"]
        raw = jobs["fio/raw_rand_read"] = copy.deepcopy(ext2)
        raw["systems"]["linux"]["metrics"]["latency"]["value"] = 4
        path.write_text(json.dumps(run))
        build(self.history, self.site)
        index = self.index(self.site)
        entry = index["runs"][0]
        self.assertEqual((entry["measured"], entry["expected"]), (6, 6))
        for group, score in (("fio", 2), ("fio-ext2", 1), ("fio-raw", 4)):
            scores = entry["suites"][group]["scores"]
            self.assertAlmostEqual(scores["kernelet"], score)
            self.assertIsNone(scores["gvisor"])
        self.assertEqual(index["workloads"]["fio/raw_rand_read"]["group"], "fio-raw")

    def test_device_suites_require_three_vms_and_do_not_change_other_suites(self):
        self.record(1, "main")
        path = self.history / "runs/1.json"
        run = json.loads(path.read_text())
        jobs = run["workloads"]
        original = jobs["lmbench/process_getppid_lat"]
        original["systems"]["gvisor"] = {"status": "unsupported"}
        jobs["sqlite/other"] = copy.deepcopy(original)
        fio = jobs["fio/ext2_seq_read_bw"] = copy.deepcopy(original)
        fio["metrics"]["latency"]["higher"] = True
        fio["systems"]["kernelet"]["metrics"]["latency"]["value"] = 4
        jobs["fio/ext2_seq_write_bw"] = copy.deepcopy(original)
        vsock = jobs["vsock/stream"] = copy.deepcopy(original)
        vsock["systems"]["linux"]["metrics"]["latency"]["value"] = 2
        path.write_text(json.dumps(run))
        build(self.history, self.site)
        entry = self.index(self.site)["runs"][0]
        self.assertEqual((entry["measured"], entry["expected"]), (15, 17))
        self.assertEqual(entry["suites"]["fio"]["scores"],
                         {"kernelet": 2, "asterinas": 1, "linux": 1, "gvisor": None})
        suites = entry["suites"]
        self.assertEqual(suites["vsock"]["shared"], 1)
        self.assertEqual(suites["vsock"]["scores"],
                         {"kernelet": 2, "asterinas": 2, "linux": 1, "gvisor": None})
        for name in ("lmbench", "sqlite"):
            self.assertEqual(suites[name]["shared"], 0)
        vsock["systems"]["asterinas"]["status"] = "failed"
        path.write_text(json.dumps(run))
        build(self.history, self.site)
        suite = self.index(self.site)["runs"][0]["suites"]["vsock"]
        self.assertEqual(suite["shared"], 0)
        self.assertEqual(suite["scores"], dict.fromkeys(SYSTEMS))

    def test_suite_cohort_tracks_coverage_and_settings_but_not_values(self):
        for run_id in range(1, 6):
            self.record(run_id, "main", "lmbench/test")
            path = self.history / f"runs/{run_id}.json"
            record = json.loads(path.read_text())
            job = record["workloads"]["lmbench/test"]
            if run_id == 3:
                job["systems"]["linux"]["settings"] = {"vcpus": 8}
            if run_id == 4:
                record["workloads"]["lmbench/extra"] = copy.deepcopy(job)
            if run_id == 5:
                job["systems"]["gvisor"]["metrics"]["latency"]["value"] = 0
            path.write_text(json.dumps(record))

        build(self.history, self.site)
        scores = [run["suites"]["lmbench"] for run in self.index(self.site)["runs"]]
        self.assertEqual(scores[0]["cohort"], scores[1]["cohort"])
        self.assertEqual(len({score["cohort"] for score in scores}), 4)
        self.assertEqual(scores[-1]["shared"], 0)
        self.assertEqual(scores[-1]["scores"], dict.fromkeys(SYSTEMS))

    def test_feature_run_does_not_become_the_default_without_main_runs(self):
        self.record(1, "feature")
        build(self.history, self.site)
        self.assert_dashboard(self.site, "main", [])
        self.assert_dashboard(self.site / "main", "main", [])
        self.assert_dashboard(self.site / "feature", "feature", ["1"])

    def test_branch_urls_preserve_names_without_path_or_asset_collisions(self):
        branches = ["feature/foo", "feature~2Ffoo", "trends", "runs", "index.json", "测试", "../outside"]
        for run_id, branch in enumerate(branches, 1):
            self.record(run_id, branch)
        build(self.history, self.site)
        paths = [branch_path(branch) for branch in branches]
        self.assertEqual(len(paths), len(set(paths)))
        self.assertEqual(paths[:3], ["feature~2Ffoo", "feature~7E2Ffoo", "~74rends"])
        for run_id, (branch, path) in enumerate(zip(branches, paths), 1):
            self.assert_dashboard(self.site / path, branch, [str(run_id)])
        self.assertFalse((self.site.parent / "outside").exists())
        self.assertIn("Performance trends", (self.site / "trends/index.html").read_text())


if __name__ == "__main__":
    unittest.main()
