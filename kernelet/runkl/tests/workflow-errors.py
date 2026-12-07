#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Check actionable workflow errors and preservation of command diagnostics."""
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


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print("Usage: workflow-errors.py\n" + __doc__)
        sys.exit(0)
    unittest.main()
