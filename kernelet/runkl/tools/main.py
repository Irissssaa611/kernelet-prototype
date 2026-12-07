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
from manager import WORK, remote, write_json

RUNS = WORK / "runs"
DAEMON = WORK / "daemon"


@contextlib.contextmanager
def locked(wait=True):
    WORK.mkdir(parents=True, exist_ok=True)
    with (WORK / "lock").open("a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | (0 if wait else fcntl.LOCK_NB))
        except BlockingIOError as exc:
            raise RuntimeError("Manager VM is in use by another workflow command.") from exc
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
    return ["python3", "/opt/runkl/workload.py", action, r["manager"], r["container"], *args]


def active():
    return [r for r in records() if r["state"] == "running"]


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


def materialize(vm, r, index, log):
    if r.get("pending_vm") == vm["name"]:
        remote(vm, guest(r, "rm"), check=True, stdout=log, stderr=log)
    r["pending_vm"] = vm["name"]
    save(r)
    images.load(vm, r["image_id"], r["manager"], index, log)
    ref = r["image_id"][7:] if r["manager"] == "podman" else images.tag(r["image_id"])
    remote(vm, guest(r, "create", ref, r["terminal"]), check=True, stdout=log, stderr=log)
    container_id = r["container"]
    if r["manager"] != "containerd":
        result = remote(vm, [r["manager"], "inspect", "--format", "{{.Id}}", container_id],
                        check=True, stdout=subprocess.PIPE, text=True)
        container_id = result.stdout.strip()
    r["vm"] = r.pop("pending_vm")
    r["resident"] = True
    r["container_id"] = container_id
    save(r)


def retire(index, vm, log):
    needed = set(index["sources"].values())
    needed.update(r.get("image_id") for r in records() if r["state"] in ("created", "running"))
    for image_id in list(index["archives"]):
        if image_id in needed:
            continue
        if manager.alive(vm):
            # Exited workloads are inspectable on the host. Release their obsolete VM copies.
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
    try:
        if file and not file.is_file():
            raise ValueError(f"Dockerfile does not exist: {file}")
        vm = prepare()
        index = images.read_index()
        with (directory(r) / "build.log").open("wb") as log:
            r["image_id"] = images.resolve(vm, file, reference, index, log)
            materialize(vm, r, index, log)
            r["state"] = "created"
            save(r)
            retire(index, vm, log)
    except Exception as exc:
        r.update(state="failed", error=str(exc))
        save(r)
        raise RuntimeError(f"Create failed for {name} ({r['id']}): {exc}. See {directory(r)}") from exc
    print(f"Created {name} (run ID {r['id']}, image {r['image_id']})", file=output, flush=True)
    return vm, r


def stream(vm, r):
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


def record_exit(vm, r, code, status):
    with (directory(r) / "manager.log").open("wb") as log:
        remote(vm, ["journalctl", "-b", "--no-pager", "-u", "docker", "-u", "containerd",
                    "-u", "runkl-control"], stdout=log, check=True)
    path = "/var/lib/runkl-workloads/" + r["container"] + "/sandbox.log"
    with (directory(r) / "runtime.log").open("wb") as log:
        remote(vm, ["sh", "-ec", 'if test -f "$1"; then cat "$1"; fi', "sh", path],
               check=True, stdout=log)
    shutil.copyfile(manager.paths(vm)[2], directory(r) / "serial.log")
    r.pop("owner", None)
    r.update(state="exited", guest_exit=code, attach_status=status)
    save(r)


def started(pid):
    # /proc stat field 22 disambiguates a reused PID.
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(") ", 1)[1].split()[19]
    except FileNotFoundError:
        return None


def guest_state(vm, r):
    result = remote(vm, guest(r, "status"), capture_output=True, text=True, check=True)
    return json.loads(result.stdout)


def reconcile():
    vm = manager.current()
    recovered_exit = False
    for r in active():
        owner = r.get("owner")
        if owner and started(owner["pid"]) == owner["start"]:
            continue
        if not manager.alive(vm) or vm["name"] != r["vm"]:
            r.update(state="interrupted", guest_exit=None)
            save(r)
            continue
        state = guest_state(vm, r)
        if state["Status"] in ("exited", "stopped"):
            record_exit(vm, r, state.get("ExitCode"), None)
            recovered_exit = True
        elif state["Status"] == "created":
            r.update(state="created", error="Previous start did not complete.")
            save(r)
    if recovered_exit and not DAEMON.exists() and not active():
        manager.stop()


def finish(vm, r, status):
    state = guest_state(vm, r)
    if state.get("Error"):
        record_exit(vm, r, None, status)
        r.update(state="failed", error=state["Error"])
        save(r)
        if not DAEMON.exists() and not active():
            manager.stop()
        raise RuntimeError(f"Workload start failed: {r['error']}. See {directory(r)}")
    if state.get("Status") not in ("exited", "stopped") or state.get("ExitCode") is None:
        raise RuntimeError(f"Could not confirm guest exit for {r['name']} ({r['id']}); manager VM retained.")
    code = state["ExitCode"]
    record_exit(vm, r, code, status)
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
    vm = manager.current()
    resident = manager.alive(vm) and vm["name"] in (r.get("vm"), r.get("pending_vm"))
    if r["state"] != "removed" and resident:
        remote(vm, guest(r, "rm"), check=True)
    for path in directory(r).glob("*.log"):
        path.unlink()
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
            print(f"Manager VM ready: {vm['name']}")
            return 0
        if cmd == "stop-manager":
            if active():
                raise ValueError("Manager VM is in use by a running workload.")
            manager.stop()
            DAEMON.unlink(missing_ok=True)
            return 0
        if cmd == "build-runkl-image":
            file = Path(os.path.abspath(env["DOCKERFILE"])) if env.get("DOCKERFILE") else None
            vm = prepare()
            try:
                index = images.read_index()
                with (WORK / "image-build.log").open("wb") as log:
                    image_id = images.resolve(vm, file, env.get("RUNKL_SOURCE_IMAGE"), index, log)
                    retire(index, vm, log)
                print(image_id)
            except Exception as exc:
                raise RuntimeError(f"Image build failed: {exc}. See {WORK / 'image-build.log'}") from exc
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
            if cmd != "start-runkl" or r["state"] != "created":
                raise ValueError(f"Workload {r['name']} ({r['id']}) is {r['state']}.")
            vm = prepare()
            if vm["name"] != r["vm"]:
                with (directory(r) / "build.log").open("ab") as log:
                    materialize(vm, r, images.read_index(), log)
        r["state"] = "running"
        r["owner"] = {"pid": os.getpid(), "start": started(os.getpid())}
        save(r)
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
        print(error, file=sys.stderr)
        sys.exit(1)
