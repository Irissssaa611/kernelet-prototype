# SPDX-License-Identifier: MPL-2.0
"""Container manager operations executed inside the Linux VM."""
import contextlib
import fcntl
import json
import os
import select
import shutil
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import threading

MOUNT = Path("/var/lib/runkl-workloads")


def call(*args, **kwargs):
    return subprocess.run(args, check=True, **kwargs)


def user_ids(root, spec):
    user, _, group = (spec or "0").partition(":")
    def entries(name):
        path = (root / "etc" / name).resolve()
        if not path.is_relative_to(root) or (path.exists() and not path.is_file()):
            raise ValueError(f"Unsupported image account database: /etc/{name}")
        if not path.exists():
            return []
        return [row.split(":") for row in path.read_text().splitlines() if row and not row.startswith("#")]

    passwd = next((row for row in entries("passwd") if user in (row[0], row[2])), None)
    if not user.isdecimal() and not passwd:
        raise ValueError(f"Unrecognized image USER: {user}")
    uid = int(user) if user.isdecimal() else int(passwd[2])
    gid = int(passwd[3]) if passwd else 0
    if group:
        groups = {row[0]: row[2] for row in entries("group")}
        gid = int(group if group.isdecimal() else groups[group])
    return {"uid": uid, "gid": gid}


def mounted(path):
    # A native snapshot is a bind mount and can share the parent's device.
    if not path.exists():
        return False
    result = subprocess.run(["mountpoint", "-q", path])
    if result.returncode not in (0, 32):
        result.check_returncode()
    return result.returncode == 0


def ctr_create(name, image, tty):
    base = MOUNT / name
    root = base / "root"
    root.mkdir(parents=True, exist_ok=True)
    (base / "image").write_text(image)
    call("ctr", "images", "mount", "--snapshotter=native", image, root)
    try:
        config = json.loads(subprocess.check_output(["docker", "image", "inspect", image]))[0]["Config"]
        if config.get("Volumes"):
            raise ValueError("Image Volumes require an unsupported guest mount")
        args = (config.get("Entrypoint") or []) + (config.get("Cmd") or [])
        spec = {"ociVersion": "1.1.0", "root": {"path": str(root)},
                "annotations": {"org.asterinas.runkl.snapshot": "managed"},
                "process": {"cwd": config.get("WorkingDir") or "/", "terminal": tty,
                            "env": config.get("Env") or [], "args": args,
                            "user": user_ids(root, config.get("User"))},
                "linux": {"namespaces": [{"type": "uts"}, {"type": "ipc"}, {"type": "mount"}]}}
        path = base / "config.json"
        path.write_text(json.dumps(spec))
        call("ctr", "containers", "create", "--runtime=io.containerd.runkl.v2", "--config", path, name)
    except BaseException:
        call("ctr", "images", "unmount", root)
        raise


@contextlib.contextmanager
def sandbox_log(manager, name):
    # The runtime unlinks its log when the manager reaps the task.
    # Hold an fd across start so short-lived workloads remain inspectable.
    if manager == "containerd":
        state = Path("/run/runkl-ctr/default") / name
    else:
        physical = subprocess.check_output([manager, "inspect", "--format", "{{.Id}}", name], text=True).strip()
        root = Path("/run/docker/runtime-runc/moby") if manager == "docker" else Path("/run/runkl")
        state = root / physical
    stop = threading.Event()
    opened = []
    def watch():
        while not stop.is_set():
            try:
                opened.append((state / "sandbox.log").open("rb"))
                return
            except FileNotFoundError:
                stop.wait(.01)

    thread = threading.Thread(target=watch)
    thread.start()
    base = MOUNT / name
    base.mkdir(parents=True, exist_ok=True)
    try:
        yield base
    finally:
        stop.set()
        thread.join()
        if opened:
            try:
                with opened[0] as source, (base / "sandbox.log").open("wb") as target:
                    shutil.copyfileobj(source, target)
            except OSError as error:
                print(f"Warning: could not copy sandbox log: {error}", file=sys.stderr)


def ctr_start(name, tty):
    base = MOUNT / name
    if not mounted(base / "root"):
        call("ctr", "images", "mount", "--snapshotter=native", (base / "image").read_text(),
             base / "root", stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    if tty:
        return subprocess.run(["ctr", "tasks", "start", name]).returncode
    # ctr installs its stdin closer after NewTask. An immediate EOF before
    # that point leaves the task's stdin open. Its pid file marks readiness.
    pidfile = MOUNT / name / "pid"
    pidfile.unlink(missing_ok=True)
    with subprocess.Popen(["ctr", "tasks", "start", "--pid-file", pidfile, name],
                          stdin=subprocess.PIPE) as proc:
        while not pidfile.exists() and proc.poll() is None:
            time.sleep(.02)
        try:
            while proc.poll() is None:
                if select.select([sys.stdin], [], [], .1)[0]:
                    data = os.read(0, 65536)
                    if not data:
                        break
                    proc.stdin.write(data)
                    proc.stdin.flush()
        except BrokenPipeError:
            pass
        with contextlib.suppress(BrokenPipeError):
            proc.stdin.close()
        return proc.wait()


def publish(marker, attempt, status):
    """The proxy replaces this intent with the raw guest wait status after writeback."""
    with tempfile.NamedTemporaryFile(dir=marker.parent, mode="w", delete=False) as file:
        json.dump({"Attempt": attempt, "Status": status}, file)
        file.flush()
        os.fsync(file.fileno())
    os.replace(file.name, marker)
    fd = os.open(marker.parent, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def main():
    action, manager, name, *args = sys.argv[1:]
    if action == "create":
        image, terminal = args
        tty = terminal == "tty"
        if manager == "containerd":
            ctr_create(name, image, tty)
        else:
            flags = (["--runtime=runkl", "--network=none"] if manager == "docker" else
                     ["--security-opt=no-new-privileges"])
            call(manager, "create", "--name", name, *flags, "-it" if tty else "-i", image)
    elif action in ("arm", "start", "status", "recover"):
        directory, attempt, *options = args
        marker = Path(directory) / "runkl-attempt.json"
        with (marker.parent / "runkl-launch.lock").open("a") as lock:
            try:
                fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                if action not in ("status", "recover"):
                    raise
                print(json.dumps({"Status": "running", "Attempt": attempt}))
                return 0
            if action == "arm":
                publish(marker, attempt, "armed")
                return 0
            result = json.loads(marker.read_text()) if marker.exists() else {}
            if action == "start":
                if result != {"Attempt": attempt, "Status": "armed"}:
                    raise RuntimeError("Stale or cancelled launch")
                terminal, = options
                with sandbox_log(manager, name) as base:
                    (base / "sandbox.log").unlink(missing_ok=True)
                    publish(marker, attempt, "starting")
                    if manager == "containerd":
                        return ctr_start(name, terminal == "tty")
                    return subprocess.run([manager, "start", "-ai", name]).returncode
            # The launcher cannot race cancellation. An interrupted SSH command
            # arriving later must not start an already abandoned attempt.
            if action == "recover" and result == {"Attempt": attempt, "Status": "armed"}:
                publish(marker, attempt, "cancelled")
                result["Status"] = "cancelled"
            print(json.dumps(result))
    elif action == "rm":
        if manager == "containerd":
            base = MOUNT / name
            if name in subprocess.check_output(["ctr", "tasks", "list", "-q"], text=True).splitlines():
                call("ctr", "tasks", "rm", name)
            if name in subprocess.check_output(["ctr", "containers", "ls", "-q"], text=True).splitlines():
                call("ctr", "containers", "rm", name)
            if mounted(base / "root"):
                call("ctr", "images", "unmount", base / "root")
        elif name in subprocess.check_output([manager, "ps", "-a", "--format", "{{.Names}}"], text=True).splitlines():
            call(manager, "rm", name)
        if (MOUNT / name).exists():
            shutil.rmtree(MOUNT / name)
    return 0


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print('Usage: guest.py {create,arm,start,status,recover,rm} MANAGER NAME [ARGS...]\nContainer manager operations executed inside the Linux VM.')
        sys.exit(0)
    sys.exit(main())
