#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check actionable workflow errors and preservation of command diagnostics."""
import contextlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
import main
import guest


DISK_ERROR = (b"Error response from daemon: no space left on device\n"
              b"Traceback (most recent call last):\n"
              b"  File \"/opt/runkl/workload.py\", line 150, in main\n"
              b"subprocess.CalledProcessError: Command ('docker', 'create', 'example') failed\n")


class WorkflowErrors(unittest.TestCase):
    def test_vm_reuse_timing_excludes_build_preparation(self):
        clock = [0.0]
        vm = {"name": "manager-test", "inputs": "identity"}

        def build_inputs(archive):
            clock[0] += 2.2
            return "identity", "cpu", Path("install")

        def remote(*args, **kwargs):
            clock[0] += .2

        def mount_shares(vm):
            clock[0] += .1

        with patch.object(main.manager.time, "monotonic", side_effect=lambda: clock[0]), \
                patch.object(main.manager, "recover_boot"), patch.object(main.manager, "virtiofs_program"), \
                patch.object(main.manager, "prepare_cache"), \
                patch.object(main.manager, "build_inputs", side_effect=build_inputs), \
                patch.object(main.manager, "current", return_value=vm), \
                patch.object(main.manager, "alive", return_value=True), \
                patch.object(main.manager, "remote", side_effect=remote), \
                patch.object(main.manager, "mount_shares", side_effect=mount_shares), \
                patch.object(main.manager, "progress") as progress:
            self.assertEqual(main.manager.prepare([]), vm)
        progress.assert_any_call("Reusing running manager VM (0.30s).")

    def test_create_reports_cause_and_keeps_command_in_log(self):
        with tempfile.TemporaryDirectory() as directory:
            work = Path(directory)
            previous = {"id": "a" * 32, "name": "previous-example", "state": "exited",
                        "vm": "manager-test", "resident": True}
            def fail(vm, command, **kwargs):
                kwargs["stderr"].write(DISK_ERROR)
                raise subprocess.CalledProcessError(1, ["/tools/ssh", "-p", "1234", "root@localhost", *command])
            with patch.object(main, "WORK", work), patch.object(main, "RUNS", work / "runs"), \
                    patch.object(main, "prepare", return_value={"name": "manager-test"}), \
                    patch.object(main.manager, "current", return_value={"name": "manager-test"}), \
                    patch.object(main, "records", return_value=[previous]), \
                    patch.object(main.images, "read_index", return_value={}), \
                    patch.object(main.images, "resolve", return_value="sha256:" + "a" * 64), \
                    patch.object(main.images, "load"), patch.object(main, "remote", side_effect=fail):
                with self.assertRaises(RuntimeError) as failure:
                    main.create({"RUNKL_SOURCE_IMAGE": "example:latest", "NAME": "example"}, io.StringIO())
            message = str(failure.exception)
            self.assertIn("Could not create workload 'example'", message)
            self.assertIn("Creating the docker container failed", message)
            self.assertIn("manager VM is out of disk space", message)
            self.assertIn("exited workload 'previous-example'", message)
            self.assertIn("make rm-runkl RUN_ID=" + previous["id"], message)
            self.assertNotIn("<run-id>", message)
            self.assertNotIn("Run ID:", message)
            self.assertNotIn("/tools/ssh", message)
            self.assertNotIn("Traceback", message)
            record_path, = (work / "runs").glob("*/record.json")
            record = json.loads(record_path.read_text())
            self.assertEqual(record["state"], "failed")
            self.assertNotIn("make rm-runkl RUN_ID=" + record["id"], message)
            self.assertIn(record["id"], message)
            self.assertIn("out of disk space", record["error"])
            log = record_path.parent / "build.log"
            self.assertIn(str(log), message)
            self.assertIn(DISK_ERROR, log.read_bytes())
            self.assertIn("/tools/ssh", log.read_text())

    def test_cleanup_hint_selects_only_an_exited_resident_of_current_vm(self):
        base = {"name": "example", "vm": "current", "resident": True}
        ineligible = [dict(base, id=str(i) * 32, state=state)
                      for i, state in enumerate(("running", "created", "creating", "failed", "removed"), 1)]
        ineligible += [dict(base, id="6" * 32, state="exited", vm="old"),
                       dict(base, id="7" * 32, state="exited", resident=False)]
        eligible = dict(base, id="8" * 32, name="finished-example", state="exited")
        with patch.object(main.manager, "current", return_value={"name": "current"}), \
                patch.object(main, "records", return_value=[*ineligible, eligible]):
            message = main.disk_space_recovery()
        self.assertIn("exited workload 'finished-example'", message)
        self.assertIn("make rm-runkl RUN_ID=" + eligible["id"], message)
        for record in ineligible:
            self.assertNotIn(record["id"], message)

    def test_cleanup_hint_without_eligible_workloads_has_no_placeholder_command(self):
        with patch.object(main.manager, "current", return_value={"name": "current"}), \
                patch.object(main, "records", return_value=[]):
            message = main.disk_space_recovery()
        self.assertIn("No exited workloads", message)
        self.assertNotIn("make rm-runkl", message)
        self.assertNotIn("<run-id>", message)

    def test_cleanup_hint_accepts_legacy_resident_record(self):
        record = {"id": "9" * 32, "name": "legacy", "state": "exited", "vm": "current"}
        with patch.object(main.manager, "current", return_value={"name": "current"}), \
                patch.object(main, "records", return_value=[record]):
            self.assertIn("make rm-runkl RUN_ID=" + record["id"], main.disk_space_recovery())

    def test_old_log_messages_do_not_determine_current_failure(self):
        with tempfile.NamedTemporaryFile(mode="wb") as log:
            log.write(b"An earlier command printed no space left on device\n")
            with self.assertRaises(RuntimeError) as failure:
                with main.logged_step("Creating the docker container", log, in_manager=True):
                    log.write(b"Error response from daemon: unknown or invalid runtime name: runkl\n")
                    raise subprocess.CalledProcessError(1, ["ssh", "guest"])
            message = str(failure.exception)
            self.assertIn("unknown or invalid runtime name: runkl", message)
            self.assertNotIn("out of disk space", message)

    def test_ssh_connection_failure(self):
        message = main.command_failure(subprocess.CalledProcessError(255, ["/tools/ssh", "guest"]))
        self.assertIn("cannot connect to the manager VM", message)
        self.assertIn("make create-manager", message)

    def test_unknown_failure_has_exit_status_without_command_dump(self):
        message = main.command_failure(subprocess.CalledProcessError(7, ["some-command", "internal-argument"]),
                                       "Traceback (most recent call last):\nCommand ['some-command'] failed")
        self.assertIn("status 7", message)
        self.assertNotIn("internal-argument", message)
        self.assertNotIn("Traceback", message)

    def test_image_build_space_error_does_not_assume_guest_filesystem(self):
        message = main.command_failure(subprocess.CalledProcessError(2, ["make", "image"],
                                                                    stderr=b"no space left on device"))
        self.assertIn("host and in the manager VM", message)
        self.assertNotIn("Remove an exited workload", message)


class WorkflowRecovery(unittest.TestCase):
    def setUp(self):
        work = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.enterContext(patch.multiple(main, WORK=work, RUNS=work / "runs", DAEMON=work / "daemon"))
        self.enterContext(patch.dict(main.os.environ, {}, clear=True))
        self.vm = {"name": "current"}
        self.enterContext(patch.object(main.manager, "current", return_value=self.vm))
        self.enterContext(patch.object(main.manager, "alive", return_value=True))
        self.stop = self.enterContext(patch.object(main.manager, "stop"))
        self.enterContext(patch.object(main.images, "read_index", return_value={"sources": {}, "archives": {}}))
        self.enterContext(patch.object(main, "retire"))
        self.enterContext(patch.object(main, "remote"))
        self.state = self.enterContext(patch.object(main, "guest_state"))
        self.snapshot = self.enterContext(patch.object(main, "save_snapshot"))
        self.logs = self.enterContext(patch.object(main, "collect_logs"))
        self.r = dict(id="a" * 32, sequence=1, name="example", container="test", container_id="test", manager="containerd",
                      terminal="pipe", vm="current", image_id="sha256:" + "b" * 64, state="exited",
                      guest_exit=0, attempt="old", snapshot_generation="old")
        main.directory(self.r).mkdir(parents=True)
        (main.directory(self.r) / "root.ext2").write_bytes(b"first")
        main.save(self.r)

    def test_interrupted_cold_start_restores_again_after_vm_replacement(self):
        r = self.r
        self.state.return_value = {"Status": "cancelled"}
        with patch.object(main.images, "load"), patch.object(main, "restore_snapshot") as restore:
            main.materialize(self.vm, r, {}, io.BytesIO())
            main.begin_attempt(self.vm, r)
            self.state.return_value["Attempt"] = r["attempt"]
            with patch.object(main, "started", return_value=None):
                main.reconcile()
            recovered, = main.records()
            self.assertEqual(recovered["state"], "created")
            self.assertEqual(recovered["snapshot_generation"], "old")
            main.materialize({"name": "next"}, recovered, {}, io.BytesIO())
            self.assertEqual(restore.call_count, 2)
        self.snapshot.assert_not_called()

    def test_failed_ssh_cannot_reuse_a_previous_exit(self):
        for backend in ("docker", "podman", "containerd"):
            with self.subTest(backend=backend):
                r = dict(self.r, manager=backend)
                main.begin_attempt(self.vm, r)
                self.state.return_value = dict(Status="cancelled", Attempt=r["attempt"])
                with self.assertRaisesRegex(RuntimeError, "did not confirm"):
                    main.finish(self.vm, r, 255)
                recovered, = main.records()
                self.assertNotIn("guest_exit", recovered)
                self.assertEqual(recovered["state"], "created")
                self.assertEqual(recovered["snapshot_generation"], "old")
                self.snapshot.assert_not_called()

    def test_only_matching_guest_exit_can_replace_the_saved_generation(self):
        for backend in ("docker", "podman", "containerd"):
            for evidence in (dict(Status="exited", StartedAt="now", Error="", ExitCode=255),
                             dict(Status="exited", Attempt="old", WaitStatus=0),
                             dict(Status="created"), dict(Status="stopped")):
                with self.subTest(backend=backend, evidence=evidence):
                    r = dict(self.r, manager=backend)
                    main.begin_attempt(self.vm, r)
                    self.state.return_value = evidence
                    with self.assertRaisesRegex(RuntimeError, "writeback unconfirmed"):
                        main.finish(self.vm, r, 255)
                    saved, = main.active()
                    self.assertEqual(saved["snapshot_generation"], "old")
                    self.assertNotIn("guest_exit", saved)
                    self.assertEqual((main.directory(r) / "root.ext2").read_bytes(), b"first")
                    with self.assertRaises(ValueError):
                        main.main("stop-manager")
                    self.stop.assert_not_called()
                    self.snapshot.assert_not_called()

    def test_late_result_reconciles_after_launcher_disappears(self):
        r = self.r
        main.begin_attempt(self.vm, r)
        self.state.return_value = dict(Status="starting", Attempt=r["attempt"])
        with patch.object(main, "started", return_value=None):
            main.reconcile()
        self.assertEqual(main.active()[0]["state"], "unconfirmed")
        self.state.return_value = dict(Status="exited", Attempt=r["attempt"], WaitStatus=7 << 8)
        main.reconcile()
        self.assertFalse(main.active())
        self.assertEqual(main.records()[0]["guest_exit"], 7)
        self.assertEqual(main.records()[0]["snapshot_generation"], r["attempt"])

    def test_launcher_serializes_cancellation_and_does_not_publish_from_logs(self):
        base = main.directory(self.r)
        marker = base / "runkl-attempt.json"
        def invoke(action, *args):
            with patch.object(sys, "argv", ["guest", action, "containerd", "test", str(base), "id", *args]):
                return guest.main()

        invoke("arm")
        with contextlib.redirect_stdout(io.StringIO()):
            invoke("recover")
        with self.assertRaisesRegex(RuntimeError, "cancelled"):
            invoke("start", "streams")

        @contextlib.contextmanager
        def broken_log(*args):
            yield base
            raise OSError("log copy failed")

        def start(*args):
            self.assertEqual(json.loads(marker.read_text())["Status"], "starting")
            with contextlib.redirect_stdout(io.StringIO()) as output:
                invoke("recover")
            self.assertEqual(json.loads(output.getvalue())["Status"], "running")
            # The proxy writes its own record before the launcher returns.
            marker.write_text(json.dumps(dict(Status="exited", Attempt="id", WaitStatus=7 << 8)))
            return 7

        invoke("arm")
        with patch.object(guest, "sandbox_log", broken_log), patch.object(guest, "ctr_start", start):
            with self.assertRaisesRegex(OSError, "log copy"):
                invoke("start", "streams")
        self.assertEqual(json.loads(marker.read_text())["WaitStatus"], 7 << 8)

    def test_confirmed_exit_survives_failed_log_copy(self):
        r = self.r
        main.begin_attempt(self.vm, r)
        self.state.return_value = dict(Status="exited", Attempt=r["attempt"], WaitStatus=255 << 8)
        self.logs.side_effect = OSError("log unavailable")
        with patch.object(sys, "stderr", io.StringIO()):
            self.assertEqual(main.finish(self.vm, r, 255), 255)
        saved, = main.records()
        self.assertEqual(saved["guest_exit"], 255)
        self.assertEqual(saved["snapshot_generation"], r["attempt"])

    def test_pending_save_resumes_only_the_matching_disk(self):
        vm = dict(self.vm, inputs="identity")
        self.r.update(snapshot_pending=True, attempt="new")
        main.save(self.r)
        disk = main.WORK / "manager.ext4"
        disk.touch()
        resumed = dict(vm, pid=42)
        manager = main.manager
        self.enterContext(patch.object(manager, "current", return_value=vm))
        self.enterContext(patch.object(manager, "alive", side_effect=lambda v: v is resumed))
        self.enterContext(patch.object(manager, "paths", return_value=(main.WORK, disk)))
        self.enterContext(patch.object(manager, "PENDING", main.WORK / "booting.json"))
        self.enterContext(patch.object(manager, "VM_STATE", main.WORK / "manager.json"))
        for name in ("recover_boot", "virtiofs_program", "prepare_cache", "stop_shares"):
            self.enterContext(patch.object(manager, name))
        inputs = self.enterContext(patch.object(manager, "build_inputs", return_value=("identity", "cpu", "files")))
        boot = self.enterContext(patch.object(manager, "boot", return_value=resumed))
        with self.assertRaises(RuntimeError):
            manager.prepare([dict(self.r, state="running")])
        with self.assertRaises(RuntimeError):
            manager.prepare([dict(self.r, vm="other")])
        disk.unlink()
        with self.assertRaises(RuntimeError):
            main.main("stop-manager")
        disk.touch()
        inputs.return_value = ("changed", "cpu", "files")
        with self.assertRaises(RuntimeError):
            main.main("create-manager")
        self.stop.assert_not_called()
        boot.assert_not_called()
        inputs.return_value = ("identity", "cpu", "files")
        self.assertEqual(main.main("stop-manager"), 0)
        self.assertEqual(boot.call_args.kwargs["existing"], vm)
        self.assertIs(self.snapshot.call_args.args[0], resumed)
        self.assertEqual(main.records()[0]["snapshot_generation"], "new")
        self.stop.assert_called_once()

    def test_failed_save_allows_inspection_and_removal_but_blocks_stale_restart(self):
        r = self.r
        main.begin_attempt(self.vm, r)
        self.state.return_value = dict(Status="exited", Attempt=r["attempt"], WaitStatus=7 << 8)
        self.snapshot.side_effect = OSError("no space left")
        other = dict(id="c" * 32, name="other", sequence=2, state="created", vm="old")
        main.directory(other).mkdir()
        main.save(other)
        with patch.object(main, "started", return_value=None), patch.object(sys, "stderr", io.StringIO()), \
                patch.object(sys, "stdout", io.StringIO()) as output, patch.dict(main.os.environ, NAME=r["name"]):
            self.assertEqual(main.main("inspect-runkl"), 0)
            saved = json.loads(output.getvalue())
            self.assertEqual(saved["state"], "exited")
            self.assertEqual(saved["guest_exit"], 7)
            self.assertTrue(saved["snapshot_pending"])
            self.assertEqual(saved["snapshot_generation"], "old")
            with self.assertRaisesRegex(RuntimeError, "Could not save"):
                main.main("start-runkl")
            main.os.environ["NAME"] = other["name"]
            self.assertEqual(main.main("rm-runkl"), 0)
        self.assertEqual(main.records()[1]["state"], "removed")
        with self.assertRaisesRegex(RuntimeError, "Could not save"):
            main.main("stop-manager")
        self.stop.assert_not_called()
        self.snapshot.side_effect = None
        self.assertEqual(main.main("stop-manager"), 0)
        self.stop.assert_called_once()
        saved = main.records()[0]
        self.assertNotIn("snapshot_pending", saved)
        self.assertEqual(saved["snapshot_generation"], r["attempt"])


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print("Usage: workflow-errors.py\n" + __doc__)
        sys.exit(0)
    unittest.main()
