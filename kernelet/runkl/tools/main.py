#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Make entry points for the developer's workspace-local runkl workflow."""
import contextlib
import fcntl
import json
import os
from pathlib import Path
import re
import selectors
import shlex
import shutil
import subprocess
import sys
import tarfile
import time
import uuid

import images
import manager
from manager import WORK, progress, remote, write_json

RUNS = WORK / "runs"
DAEMON = WORK / "daemon"
OWNER_DIRS = Path(__file__).resolve().parents[1] / "host/src/workload_root/owners.json"


@contextlib.contextmanager
def locked(wait=True):
    WORK.mkdir(parents=True, exist_ok=True)
    with (WORK / "lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError as exc:
            if not wait:
                raise RuntimeError("Manager VM is in use by another workflow command.") from exc
            progress("Waiting for another workflow command to release the manager...")
            fcntl.flock(lock, fcntl.LOCK_EX)
        yield


def records():
    return sorted((json.loads(p.read_text()) for p in RUNS.glob("*/record.json")),
                  key=lambda r: r["sequence"])


def directory(r):
    return RUNS / r["id"]


def save(r):
    write_json(directory(r) / "record.json", r)


def select_record(items, name, run_id):
    if run_id:
        candidates = [r for r in items if r["id"] == run_id]
    elif name:
        candidates = [r for r in items if r["name"] == name][-1:]
    else:
        candidates = [r for r in items if r["state"] != "removed"]
    if len(candidates) != 1:
        choices = "\n".join(f"  {r['name']} {r['id']} {r['state']}" for r in candidates)
        if choices:
            raise RuntimeError("Select a workload with NAME or RUN_ID:\n" + choices)
        raise RuntimeError("No matching workload in this workspace.")
    return candidates[0]


def guest(r, action, *args):
    if action in ("arm", "start", "status", "recover"):
        owner = snapshot_path(r, r["container_id"]).parent
        args = (str(owner), r["attempt"], *args)
    return ["python3", "/opt/runkl/workload.py", action, r["manager"], r["container"], *args]


def active():
    """Runs that still need the live VM, including unsaved writable layers."""
    return [r for r in records() if r["state"] in ("running", "unconfirmed") or r.get("snapshot_pending")]


def validate(cmd, env):
    file, image = env.get("DOCKERFILE"), env.get("RUNKL_SOURCE_IMAGE")
    name, run_id = env.get("NAME"), env.get("RUN_ID")
    if cmd in ("build-runkl-image", "create-runkl", "run-runkl"):
        if bool(file) == bool(image):
            raise ValueError("Specify exactly one of DOCKERFILE and IMAGE.")
        if run_id:
            raise ValueError("RUN_ID selects an existing workload.")
        if image and (image.startswith("-") or not re.fullmatch(r"[a-zA-Z0-9_./:@-]+", image)):
            raise ValueError("Invalid IMAGE reference.")
        if env.get("MANAGER") not in (None, "", "docker", "podman", "containerd"):
            raise ValueError("MANAGER must be docker, podman or containerd.")
    elif file or image:
        raise ValueError("DOCKERFILE and IMAGE apply to build-runkl-image, create-runkl and run-runkl.")
    if cmd == "start-runkl" and not (name or run_id):
        raise ValueError("Specify NAME or RUN_ID to start a created workload.")
    if cmd not in ("build-runkl-image", "create-runkl", "run-runkl") and env.get("MANAGER"):
        raise ValueError("MANAGER selects the manager when creating a workload.")
    if cmd not in ("create-manager", "build-runkl-image", "create-runkl", "run-runkl") and env.get("MANAGER_DAEMON"):
        raise ValueError("Set MANAGER_DAEMON on create-manager, build-runkl-image, create-runkl or run-runkl.")
    if cmd in ("create-manager", "stop-manager") and (name or run_id):
        raise ValueError("NAME and RUN_ID select workloads.")
    if name and run_id:
        raise ValueError("Specify only one of NAME and RUN_ID.")
    if env.get("MANAGER_DAEMON") not in (None, "", "0", "1"):
        raise ValueError("MANAGER_DAEMON must be 0 or 1.")


def disk_space_recovery():
    vm = manager.current()
    if vm:
        for r in records():
            if r["state"] == "exited" and r.get("vm") == vm["name"] and r.get("resident", True):
                return (f"To free space, remove the exited workload '{r['name']}', then retry:\n"
                        f"  make rm-runkl RUN_ID={r['id']}")
    return "No exited workloads are available to remove. Check disk usage inside the manager VM."


def command_failure(error, output="", in_manager=False):
    """Explain a failed command without exposing its transport invocation."""
    if not output:
        output = error.stderr or error.stdout or ""
    if isinstance(output, bytes):
        output = output.decode(errors="replace")
    output = re.sub(r"\x1b\[[0-?]*[ -/]*[@-~]", "", output)
    # The guest helper's traceback repeats the command, not the daemon's cause.
    diagnostic = output.split("Traceback (most recent call last):", 1)[0]
    if "no space left on device" in diagnostic.lower():
        if in_manager:
            return "the manager VM is out of disk space.\n" + disk_space_recovery()
        return "a filesystem is out of disk space. Check free space on the host and in the manager VM."
    command = error.cmd
    if isinstance(command, (list, tuple)) and command and Path(str(command[0])).name == "ssh" and error.returncode == 255:
        return ("cannot connect to the manager VM over SSH.\n"
                "Run `make create-manager` to check the manager, then retry.")
    lines = [line.strip() for line in diagnostic.splitlines() if line.strip()]
    causes = [line for line in lines if re.search(r"\b(error|fatal|failed)\b", line, re.I)
              and not line.startswith(("Command ", "make[", "make:"))]
    if causes:
        return "\n".join(causes[-3:])
    return f"the command exited with status {error.returncode}. See the log for details."


@contextlib.contextmanager
def logged_step(description, log, in_manager=False):
    log.flush()
    start = log.tell()
    try:
        yield
    except subprocess.CalledProcessError as error:
        log.flush()
        # Read only this operation's diagnostics, bounded for large build logs.
        with open(log.name, "rb") as source:
            source.seek(0, os.SEEK_END)
            source.seek(max(start, source.tell() - 16384))
            output = source.read()
        log.write(f"\n{error}\n".encode())
        reason = command_failure(error, output, in_manager)
        raise RuntimeError(f"{description} failed: {reason}") from error


def snapshot_path(r, container_id):
    """Resolve the writable layer in the supplied rootful manager profiles."""
    template = json.loads(OWNER_DIRS.read_text())[r["manager"]]
    return Path(template.replace("{id}", container_id)) / "runkl-root.ext2"


def save_snapshot(vm, r):
    """Publish a complete, detached disk before the disposable manager VM can be removed."""
    disk = snapshot_path(r, r["container_id"])
    staging = manager.paths(vm)[0] / "stage" / (r["id"] + ".ext2")
    staging.unlink(missing_ok=True)
    try:
        # Open read-only first. flock by pathname would create a missing image.
        remote(vm, ["sh", "-ec", 'exec 9<"$1"; flock -w 15 9; cp --sparse=always /proc/self/fd/9 "$2"',
                    "sh", disk, manager.STAGE_MOUNT / staging.name], check=True)
        with staging.open("rb") as file:
            os.fsync(file.fileno())
        staging.replace(directory(r) / "root.ext2")
        manager.sync_directory(directory(r))
    finally:
        staging.unlink(missing_ok=True)


def restore_snapshot(vm, r, container_id):
    """A replacement manager has a new container record for the same run."""
    source = directory(r) / "root.ext2"
    disk = snapshot_path(r, container_id)
    staging = manager.paths(vm)[0] / "stage" / (r["id"] + ".ext2")
    staging.unlink(missing_ok=True)
    try:
        subprocess.run(["cp", "--reflink=auto", "--sparse=always", source, staging], check=True)
        remote(vm, ["cp", "--sparse=always", "--", manager.STAGE_MOUNT / staging.name, disk], check=True)
    finally:
        staging.unlink(missing_ok=True)


def has_snapshot(r):
    """Older run records only identified a saved image by its presence."""
    return bool(r.get("snapshot_generation")) or (directory(r) / "root.ext2").is_file()


def materialize(vm, r, index, log):
    if r.get("pending_vm") == vm["name"]:
        with logged_step("Removing the incomplete container", log, in_manager=True):
            remote(vm, guest(r, "rm"), check=True, stdout=log, stderr=log)
    r["pending_vm"] = vm["name"]
    save(r)
    with logged_step("Loading the workload image into the manager VM", log, in_manager=True):
        images.load(vm, r["image_id"], r["manager"], index, log)
    ref = r["image_id"][7:] if r["manager"] == "podman" else images.tag(r["image_id"])
    progress(f"Creating {r['manager']} container for '{r['name']}'...")
    with logged_step(f"Creating the {r['manager']} container", log, in_manager=True):
        remote(vm, guest(r, "create", ref, r["terminal"]), check=True, stdout=log, stderr=log)
    container_id = r["container"]
    if r["manager"] != "containerd":
        with logged_step("Reading the created container's ID", log, in_manager=True):
            result = remote(vm, [r["manager"], "inspect", "--format", "{{.Id}}", container_id],
                            check=True, stdout=subprocess.PIPE, stderr=log, text=True)
        container_id = result.stdout.strip()
    if has_snapshot(r):
        restore_snapshot(vm, r, container_id)
    r["vm"] = r.pop("pending_vm")
    r["resident"] = True
    r["container_id"] = container_id
    save(r)


def retire(index, vm, log):
    needed = set(index["sources"].values())
    needed.update(r.get("image_id") for r in records() if r["state"] in ("created", "running", "exited", "unconfirmed"))
    for image_id in list(index["archives"]):
        if image_id in needed:
            continue
        if manager.alive(vm):
            # Only obsolete, non-restartable records can reach this path.
            for old in records():
                if old.get("image_id") == image_id and old.get("vm") == vm["name"]:
                    remote(vm, guest(old, "rm"), check=True, stdout=log, stderr=log)
                    old["resident"] = False
                    save(old)
            images.drop_copies(vm, image_id, index["sources"], log)
        del index["archives"][image_id]
        write_json(images.CACHE / "index.json", index)
        images.archive(image_id).unlink(missing_ok=True)
    if images.CACHE.exists():
        write_json(images.CACHE / "index.json", index)


def prepare():
    vm = manager.prepare(active())
    if os.environ.get("MANAGER_DAEMON") == "1":
        DAEMON.touch()
    return vm


def create(env, output):
    file = Path(os.path.abspath(env["DOCKERFILE"])) if env.get("DOCKERFILE") else None
    reference = env.get("RUNKL_SOURCE_IMAGE")
    name = env.get("NAME") or (file.parent.name if file else reference.split("@")[0].split("/")[-1].split(":")[0])
    r = {"id": uuid.uuid4().hex, "name": name, "sequence": time.time_ns(), "state": "creating",
         "source": str(file) if file else reference, "manager": env.get("MANAGER") or "docker",
         "terminal": "tty" if all(os.isatty(i) for i in (0, 1, 2)) else "streams"}
    r["container"] = "runkl-" + r["id"]
    directory(r).mkdir(parents=True)
    save(r)
    log_path = None
    try:
        if file and not file.is_file():
            raise ValueError(f"Dockerfile does not exist: {file}")
        log_path = WORK / "prepare.log"
        vm = prepare()
        index = images.read_index()
        log_path = directory(r) / "build.log"
        with log_path.open("wb") as log:
            with logged_step("Preparing the workload image", log):
                r["image_id"] = images.resolve(vm, file, reference, index, log)
            materialize(vm, r, index, log)
            r["state"] = "created"
            save(r)
            retire(index, vm, log)
    except Exception as exc:
        reason = command_failure(exc) if isinstance(exc, subprocess.CalledProcessError) else str(exc)
        r.update(state="failed", error=reason)
        save(r)
        details = f"\nLog: {log_path}" if log_path else ""
        raise RuntimeError(f"Could not create workload '{name}'.\n{reason}{details}") from exc
    print(f"Created {name} (run ID {r['id']}, image {r['image_id']})", file=output, flush=True)
    return vm, r


def stream(vm, r):
    progress(f"Starting workload '{r['name']}'...")
    tty = r["terminal"] == "tty"
    command = manager.ssh_args(vm, tty) + [shlex.join(guest(r, "start", r["terminal"]))]
    with (directory(r) / "stdout.log").open("wb", buffering=0) as out, \
         (directory(r) / "stderr.log").open("wb", buffering=0) as err, \
         subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc, \
         selectors.DefaultSelector() as sel:
        for pipe, outputs in ((proc.stdout, (out, sys.stdout.buffer)), (proc.stderr, (err, sys.stderr.buffer))):
            sel.register(pipe, selectors.EVENT_READ, outputs)
        while sel.get_map():
            for key, _ in sel.select():
                data = os.read(key.fd, 65536)
                if not data:
                    sel.unregister(key.fd)
                    continue
                log, console = key.data
                log.write(data)
                if console:
                    try:
                        console.write(data)
                        console.flush()
                    except BrokenPipeError:
                        # A downstream reader may exit before the guest does.
                        sel.modify(key.fd, selectors.EVENT_READ, (log, None))
        return proc.wait()


def collect_logs(vm, r):
    with (directory(r) / "manager.log").open("wb") as log:
        remote(vm, ["journalctl", "-b", "--no-pager", "-u", "docker", "-u", "containerd",
                    "-u", "runkl-control"], stdout=log, check=True)
    path = "/var/lib/runkl-workloads/" + r["container"] + "/sandbox.log"
    with (directory(r) / "runtime.log").open("wb") as log:
        remote(vm, ["sh", "-ec", 'if test -f "$1"; then cat "$1"; fi', "sh", path],
               check=True, stdout=log)
    shutil.copyfile(manager.paths(vm)[2], directory(r) / "serial.log")


def complete_snapshot(vm, r):
    """Publish a new generation only after the detached disk is durable."""
    if vm and vm["name"] == r["vm"] and not manager.alive(vm):
        vm = manager.prepare(active())
    if not manager.alive(vm) or vm["name"] != r["vm"]:
        raise RuntimeError(f"Unsaved disk for {r['name']} needs the original manager VM.")
    try:
        save_snapshot(vm, r)
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        r["snapshot_error"] = str(error)
        save(r)
        raise RuntimeError(f"Could not save the writable layer for {r['name']}: {error}. "
                           "Manager retained. After fixing the storage error, use stop-manager to save and shut down "
                           "or create-manager to save and keep the VM running. start-runkl reruns the application.") from error
    r["snapshot_generation"] = r["attempt"]
    r.pop("snapshot_pending", None)
    r.pop("snapshot_error", None)
    save(r)


def record_exit(vm, r, code, status):
    # Commit the observed exit before any fallible disk or log copy.
    r.pop("owner", None)
    r.pop("error", None)
    r.update(state="exited", guest_exit=code, attach_status=status, snapshot_pending=True)
    save(r)
    try:
        complete_snapshot(vm, r)
    finally:
        try:
            collect_logs(vm, r)
        except (OSError, RuntimeError, subprocess.SubprocessError) as error:
            print(f"Warning: could not collect logs for {r['name']}: {error}", file=sys.stderr)


def started(pid):
    # /proc stat field 22 disambiguates a reused PID.
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()[19]
    except FileNotFoundError:
        return None


def guest_state(vm, r):
    result = remote(vm, guest(r, "recover"), capture_output=True, text=True, check=True)
    return json.loads(result.stdout)


def begin_attempt(vm, r):
    r["attempt"] = uuid.uuid4().hex
    remote(vm, guest(r, "arm"), check=True)
    r["owner"] = {"pid": os.getpid(), "start": started(os.getpid())}
    r["state"] = "running"
    for field in ("error", "guest_exit", "attach_status"):
        r.pop(field, None)
    save(r)


def observe_attempt(vm, r, status):
    """Resolve only this start, including recovery after the caller disappeared."""
    state = guest_state(vm, r)
    if state.get("Attempt") == r.get("attempt") and r.get("attempt"):
        phase = state.get("Status")
        if phase == "running":
            return
        if phase == "cancelled":
            r.pop("owner", None)
            r.update(state="created", error="Manager did not confirm this start", attach_status=status)
            save(r)
            return
        if phase == "exited" and isinstance(state.get("WaitStatus"), int):
            code = os.waitstatus_to_exitcode(state["WaitStatus"])
            record_exit(vm, r, code if code >= 0 else 128 - code, status)
            return
    # A manager exit (including 255) is not proof of a successful guest sync.
    # Keep the old generation and recheck for a late proxy result on recovery.
    r.pop("owner", None)
    r.update(state="unconfirmed", error="Guest writeback unconfirmed, manager VM retained",
             attach_status=status)
    save(r)


def reconcile():
    vm = manager.current()
    recovered_exit = False
    for r in active():
        if r.get("snapshot_pending"):
            continue
        owner = r.get("owner")
        if owner and started(owner["pid"]) == owner["start"]:
            continue
        if not manager.alive(vm) or vm["name"] != r["vm"]:
            r.update(state="unconfirmed", guest_exit=None, error="Original manager VM unavailable")
            save(r)
            continue
        try:
            observe_attempt(vm, r, None)
        except (RuntimeError, OSError, subprocess.SubprocessError) as error:
            # Recovery of a single run must not prevent inspecting or removing others.
            print(f"Warning: recovery of {r['name']} failed: {error}", file=sys.stderr)
            continue
        recovered_exit |= r["state"] == "exited"
    if recovered_exit and not DAEMON.exists() and not active():
        manager.stop()


def finish(vm, r, status):
    progress("Collecting workload exit status and logs...")
    observe_attempt(vm, r, status)
    if r["state"] == "running":
        raise RuntimeError(f"Could not confirm guest exit for {r['name']} ({r['id']}); manager VM retained.")
    if r["state"] != "exited":
        raise RuntimeError(f"Workload start failed: {r['error']}. See {directory(r)}")
    code = r["guest_exit"]
    with (directory(r) / "build.log").open("ab") as log:
        retire(images.read_index(), vm, log)
    if not DAEMON.exists() and not active():
        manager.stop()
    print(f"guest_exit={code}", file=sys.stderr, flush=True)
    return code


def inspect(r):
    print(json.dumps(r, indent=2), flush=True)
    if r["state"] == "running" and manager.alive(vm := manager.current()):
        remote(vm, guest(r, "status"), check=True)
    files = ["stdout.log", "stderr.log"]
    if r["state"] == "failed":
        files.append("build.log")
    for name in files:
        path = directory(r) / name
        if path.exists():
            with path.open("rb") as f:
                shutil.copyfileobj(f, sys.stdout.buffer)


def remove(r):
    if r["state"] == "running":
        raise ValueError(f"Workload {r['name']} ({r['id']}) is running.")
    if r["state"] == "removed" and "image_id" not in r:
        return
    progress(f"Removing workload '{r['name']}'...")
    vm = manager.current()
    resident = manager.alive(vm) and vm["name"] in (r.get("vm"), r.get("pending_vm"))
    if r["state"] != "removed" and resident:
        remote(vm, guest(r, "rm"), check=True)
    (directory(r) / "root.ext2").unlink(missing_ok=True)
    for path in directory(r).glob("*.log"):
        path.unlink()
    r.pop("snapshot_pending", None)
    r["state"] = "removed"
    save(r)
    index = images.read_index()
    with open(os.devnull, "wb") as log:
        image_id = r.get("image_id")
        other_users = any(item["state"] != "removed" and item.get("resident", True) and item.get("image_id") == image_id
                          and vm and item.get("vm") == vm["name"] for item in records())
        if image_id and manager.alive(vm) and r.get("vm") == vm["name"] and not other_users:
            images.drop_copies(vm, image_id, index["sources"], log)
        retire(index, vm, log)
    save({key: r[key] for key in ("id", "name", "sequence", "state")})


def main(cmd):
    env = os.environ
    validate(cmd, env)
    with locked(wait=cmd != "stop-manager"):
        reconcile()
        if cmd == "create-manager":
            vm = prepare()
            for pending in active():
                if pending.get("snapshot_pending"):
                    complete_snapshot(vm, pending)
            print(f"Manager VM ready: {vm['name']}")
            return 0
        if cmd == "stop-manager":
            for pending in active():
                if pending.get("snapshot_pending"):
                    complete_snapshot(manager.current(), pending)
            if active():
                raise ValueError("Manager VM has running workloads or unconfirmed guest writeback.")
            manager.stop()
            DAEMON.unlink(missing_ok=True)
            return 0
        if cmd == "build-runkl-image":
            file = Path(os.path.abspath(env["DOCKERFILE"])) if env.get("DOCKERFILE") else None
            vm = prepare()
            try:
                index = images.read_index()
                with (WORK / "image-build.log").open("wb") as log:
                    with logged_step("Preparing the workload image", log):
                        image_id = images.resolve(vm, file, env.get("RUNKL_SOURCE_IMAGE"), index, log)
                    retire(index, vm, log)
                print(image_id)
            except Exception as exc:
                reason = command_failure(exc) if isinstance(exc, subprocess.CalledProcessError) else str(exc)
                raise RuntimeError(f"Could not prepare the workload image.\n{reason}\n"
                                   f"Log: {WORK / 'image-build.log'}") from exc
            finally:
                if not DAEMON.exists() and not active():
                    manager.stop()
            return 0
        if cmd in ("create-runkl", "run-runkl"):
            vm, r = create(env, sys.stdout if cmd == "create-runkl" else sys.stderr)
            if cmd == "create-runkl":
                return 0
        else:
            r = select_record(records(), env.get("NAME"), env.get("RUN_ID"))
            if cmd == "inspect-runkl":
                inspect(r)
                return 0
            if cmd == "rm-runkl":
                remove(r)
                return 0
            if cmd != "start-runkl" or r["state"] not in ("created", "exited"):
                raise ValueError(f"Workload {r['name']} ({r['id']}) is {r['state']}.")
            if r.get("snapshot_pending"):
                complete_snapshot(manager.current(), r)
            if (r["state"] == "exited" or has_snapshot(r)) and not (directory(r) / "root.ext2").is_file():
                raise RuntimeError("Cannot restart without the saved writable layer.")
            vm = prepare()
            if vm["name"] != r["vm"]:
                with (directory(r) / "build.log").open("ab") as log:
                    materialize(vm, r, images.read_index(), log)
            elif has_snapshot(r):
                # A missing resident image must not silently trigger a fresh import.
                remote(vm, ["test", "-s", snapshot_path(r, r["container_id"])], check=True)
        begin_attempt(vm, r)
    status = stream(vm, r)
    with locked():
        return finish(vm, r, status)


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print("Usage: main.py {build-runkl-image,create-manager,stop-manager,create-runkl,start-runkl,run-runkl,inspect-runkl,rm-runkl}\nMake entry points for the developer's workspace-local runkl workflow.")
        sys.exit(0)
    try:
        sys.exit(main(sys.argv[1]))
    except (ValueError, RuntimeError, OSError, subprocess.SubprocessError, tarfile.TarError, EOFError) as error:
        reason = (f"{sys.argv[1]} failed: {command_failure(error)}"
                  if isinstance(error, subprocess.CalledProcessError) else str(error))
        print(reason, file=sys.stderr)
        sys.exit(1)
