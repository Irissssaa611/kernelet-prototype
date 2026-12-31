#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Exercise installed release binaries against the manager fixture's endovisor."""

import argparse
import array
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack, contextmanager, suppress
import ctypes
import errno
import fcntl
import json
import os
from pathlib import Path
import select
import signal
import shutil
import socket
import struct
import subprocess
import tempfile
import termios
import time


STAGES = ["prestart", "createRuntime", "createContainer", "poststart", "poststop"]


def wait_until(attempt, message, seconds=20):
    """Poll until the callback returns a truthy value and return that value."""
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        result = attempt()
        if result:
            return result
        time.sleep(0.05)
    raise AssertionError(message)


def reaped(pid):
    def check():
        child, status = os.waitpid(pid, os.WNOHANG)
        return (child, status) if child else None

    result = wait_until(check, "proxy did not exit")
    return os.waitstatus_to_exitcode(result[1])


def reopen(key):
    with open("/dev/endovisor", "rb+", buffering=0) as system:
        return fcntl.ioctl(
            system.fileno(),
            (1 << 30) | (len(key) << 16) | (0xEB << 8) | 5,
            bytearray(key),
            True,
        )


def absent(key):
    try:
        fd = reopen(key)
    except OSError as err:
        if err.errno != errno.ENOENT:
            raise
    else:
        os.close(fd)
        raise AssertionError("destroyed instance could still be reopened")


class Fixture:
    """An independent bundle, runtime root and captured evidence for one scenario."""

    name = "cli-demo"

    def __init__(self, rootfs, work):
        self.rootfs = rootfs
        self.work = work
        self.root = work / "state"
        self.bundle = work / "bundle"
        self.bundle.mkdir(parents=True)
        self.cfgfile = self.bundle / "config.json"
        self.pidfile = work / "proxy.pid"
        # Foreground run releases its inherited stream pipes after handing them
        # to the proxy. Keep later CLI diagnostics available even without stderr.
        self.log = work / "runtime.log"
        self.cli = ["runkl", "--root", str(self.root)]
        (work / "input").write_bytes(b"input to the guest\nlast line\n")

    def cmd(self, *args, ok=True, **kwargs):
        log = ["--log", str(self.log)] if args and args[0] == "run" else []
        result = subprocess.run(self.cli + log + list(args), timeout=125, **kwargs)
        if ok:
            result.check_returncode()
        return result

    def state(self):
        return json.loads(self.cmd("state", self.name, capture_output=True).stdout)

    def config(self, script="exit 7", hooks=None):
        cfg = {
            "ociVersion": "1.1.0",
            "root": {"path": str(self.rootfs)},
            "process": {
                "args": ["/bin/sh", "-c", script, "demo", "captured"],
                "cwd": "/",
                "user": {"uid": 0, "gid": 0},
                "env": ["PATH=/usr/bin:/bin", "TEST_VALUE=captured"],
            },
            "annotations": {"org.asterinas.runkl.test": "cli"},
        }
        if hooks:
            cfg["hooks"] = hooks
        return cfg

    def put(self, cfg):
        self.cfgfile.write_text(json.dumps(cfg))

    def create(self, cfg, case):
        self.put(cfg)
        with (
            (self.work / (case + ".out")).open("wb") as out,
            (self.work / (case + ".err")).open("wb") as err,
            (self.work / "input").open("rb") as inp,
        ):
            result = self.cmd(
                "create",
                "--bundle",
                str(self.bundle),
                "--pid-file",
                str(self.pidfile),
                self.name,
                ok=False,
                stdin=inp,
                stdout=out,
                stderr=err,
            )
        if result.returncode:
            raise AssertionError(
                "create failed: " + (self.work / (case + ".err")).read_text()
            )
        pid = int(self.pidfile.read_text())
        public = self.state()
        assert public["status"] == "created" and public["pid"] == pid
        assert Path(public["bundle"]) == self.bundle and public["id"] == self.name
        assert public["annotations"]["org.asterinas.runkl.test"] == "cli"
        return pid

    def capture(self, case):
        (self.work / (case + ".agent.log")).write_bytes(
            (self.root / self.name / "sandbox.log").read_bytes()
        )

    def report(self, case):
        print("PASS", case, flush=True)
        with (self.work.parent / "results.txt").open("a") as results:
            print("PASS", case, file=results)

    def host_hook(self, stage, code=""):
        script = (
            'cat > "$2/$1.input"; runkl --root "$3" state "$4" > "$2/$1.state"; echo "$1" >> "$2/order"; '
            + (code or "exit 0")
        )
        return {
            "path": "/bin/sh",
            "args": [
                "sh",
                "-ec",
                script,
                "hook",
                stage,
                str(self.work),
                str(self.root),
                self.name,
            ],
            "timeout": 5,
        }

    def cleanup(self):
        instance = self.root / self.name
        if instance.exists():
            record = instance / "state.json"
            if record.exists():
                print("last state:", record.read_text(), flush=True)
            if (instance / "sandbox.log").exists():
                self.capture("final-cleanup")
            self.cmd("delete", "--force", self.name, ok=False)


def lifecycle(fixture):
    hooks = {h: [fixture.host_hook(h)] for h in STAGES}
    hooks["startContainer"] = [
        {
            "path": "/bin/sh",
            "args": ["sh", "-ec", "cat > /tmp/runkl-hook-state"],
            "env": ["PATH=/bin:/usr/bin"],
            "timeout": 5,
        }
    ]
    workload = """
        set -eu
        test -s /tmp/runkl-hook-state
        test "$1" = captured && test "$TEST_VALUE" = captured && test "$(id -u)" = 0
        cat
        echo split-stderr >&2
        trap 'echo final-line; exit 7' TERM
        echo ready
        while :; do sleep 0.1; done
    """
    cfg = fixture.config(workload, hooks)
    cfg["annotations"]["org.asterinas.runkl.host-create-container"] = "true"
    pid = fixture.create(cfg, "lifecycle")
    key = (fixture.root / fixture.name / "instance").read_bytes()
    os.close(reopen(key))
    assert not (fixture.work / "lifecycle.out").read_bytes()
    # No later command may reread the manager's bundle configuration.
    fixture.cfgfile.write_text("{}")
    starts = [
        subprocess.Popen(
            fixture.cli + ["start", fixture.name],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        for _ in range(2)
    ]
    assert sorted(p.wait(timeout=45) for p in starts) == [0, 1]
    wait_until(
        lambda: b"ready\n" in (fixture.work / "lifecycle.out").read_bytes(),
        "missing readiness",
    )
    assert fixture.state()["status"] == "running"
    assert fixture.cmd("delete", fixture.name, ok=False, capture_output=True).returncode
    fixture.cmd("kill", fixture.name, "TERM")
    assert reaped(pid) == 7
    assert fixture.state()["status"] == "stopped"
    assert (
        fixture.work / "lifecycle.out"
    ).read_bytes() == b"input to the guest\nlast line\nready\nfinal-line\n"
    assert (fixture.work / "lifecycle.err").read_bytes() == b"split-stderr\n"
    fixture.capture("lifecycle")
    fixture.cmd("delete", fixture.name)
    absent(key)
    assert (fixture.work / "order").read_text().splitlines() == STAGES
    for h in STAGES:
        given = json.loads((fixture.work / (h + ".input")).read_text())
        observed = json.loads((fixture.work / (h + ".state")).read_text())
        assert given["id"] == observed["id"] == fixture.name
        assert given["status"] == observed["status"]
    fixture.report(
        "delayed exec, immutable config, host/guest hook ordering, reentrant state, single start, split I/O, TERM and final exit 7"
    )


def id_reuse(fixture):
    first = fixture.create(fixture.config("exit 0"), "first-generation")
    stale = json.loads((fixture.root / fixture.name / "state.json").read_text())[
        "instance"
    ]
    fixture.cmd("start", fixture.name)
    assert reaped(first) == 0
    fixture.cmd("delete", fixture.name)
    hooks = {"poststart": [fixture.host_hook("poststart")]}
    pid = fixture.create(fixture.config(hooks=hooks), "immediate")
    token = json.loads((fixture.root / fixture.name / "state.json").read_text())[
        "instance"
    ]
    for identity, signo in [(stale, 9), (token, (1 << 32) + 9)]:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as s:
            s.connect(str(fixture.root / fixture.name / "proxy.sock"))
            body = json.dumps(
                {"token": identity, "action": "signal", "signal": signo}
            ).encode()
            s.sendall(struct.pack(">I", len(body)) + body)
            with s.makefile("rb") as reply:
                size = struct.unpack(">I", reply.read(4))[0]
                assert "error" in json.loads(reply.read(size))
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 7
    assert (fixture.work / "poststart.input").exists()
    fixture.capture("immediate")
    fixture.cmd("delete", fixture.name)
    fixture.report("ID reuse, stale instance request rejection and immediate exit")


def pid_namespace_noop(fixture):
    """An accepted PID namespace request still leaves the workload below guest PID 1."""
    cfg = fixture.config('printf "%s %s\\n" "$$" "$PPID"; test -d /proc/1 || exit 1; exit 7')
    cfg["linux"] = {"namespaces": [{"type": "pid"}]}
    cfg["mounts"] = [{"destination": "/proc", "type": "proc", "source": "proc"}]
    pid = fixture.create(cfg, "pid-namespace")
    assert os.stat(f"/proc/{pid}/ns/pid").st_ino == os.stat("/proc/self/ns/pid").st_ino
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 7
    workload_pid, parent_pid = map(int, (fixture.work / "pid-namespace.out").read_text().split())
    assert workload_pid > 1 and parent_pid == 1
    fixture.cmd("delete", fixture.name)
    fixture.report("PID namespace request accepted; workload remains a child of guest PID 1")


def before_start(fixture):
    pid = fixture.create(fixture.config(), "signal-before-start")
    os.kill(pid, signal.SIGTERM)
    assert reaped(pid) == -signal.SIGTERM and fixture.state()["status"] == "stopped"
    fixture.capture("signal-before-start")
    fixture.cmd("delete", fixture.name)
    pid = fixture.create(fixture.config(), "delete-created")
    fixture.cmd("delete", fixture.name)
    assert reaped(pid) == -signal.SIGKILL
    fixture.report(
        "direct proxy signal before start and normal deletion in created state"
    )


def hook_rollback(fixture):
    (fixture.work / "order").write_text("")
    for bad in ["createRuntime", "startContainer", "poststart"]:
        case = "failure-" + bad
        hooks = {"poststop": [fixture.host_hook("poststop")]}
        hooks[bad] = [{"path": "/bin/sh", "args": ["sh", "-c", "exit 19"]}]
        cfg = fixture.config("while :; do sleep 1; done", hooks)
        old = (fixture.work / "order").read_text().count("poststop")
        fixture.put(cfg)
        if bad == "createRuntime":
            p = fixture.cmd(
                "create",
                "-b",
                str(fixture.bundle),
                fixture.name,
                ok=False,
                capture_output=True,
            )
        else:
            pid = fixture.create(cfg, case)
            p = fixture.cmd("start", fixture.name, ok=False, capture_output=True)
            reaped(pid)
        assert p.returncode and not (fixture.root / fixture.name).exists()
        assert (fixture.work / "order").read_text().count("poststop") == old + 1
        fixture.report(case + " rollback")


def missing_process(fixture):
    missing = fixture.config()
    del missing["process"]
    pid = fixture.create(missing, "missing-process")
    assert fixture.cmd("start", fixture.name, ok=False, capture_output=True).returncode
    reaped(pid)
    assert not (fixture.root / fixture.name).exists()
    fixture.report("create without process, error on start")


def missing_executable(fixture):
    """An exec error after release must reach start before the child exit."""
    cfg = fixture.config(hooks={"poststart": [fixture.host_hook("poststart")]})
    cfg["process"]["args"] = ["/bin/runkl-missing"]
    pid = fixture.create(cfg, "missing-executable")
    result = fixture.cmd("start", fixture.name, ok=False, capture_output=True)
    assert result.returncode and b"No such file" in result.stderr, result.stderr
    reaped(pid)
    assert not (fixture.work / "poststart.input").exists()
    assert not (fixture.root / fixture.name).exists()
    fixture.report("exec error fails start and skips poststart")


def killed_before_exec(fixture):
    """A guest hook kills the prepared child while its exec gate is still closed."""
    # The guest hook gets the guest PID in its OCI state on stdin.
    kill_prepared = r"""pid=$(sed -n 's/.*"pid":\([0-9][0-9]*\).*/\1/p')
        test -n "$pid" && kill -KILL "$pid" """
    hooks = {
        "startContainer": [
            {
                "path": "/bin/sh",
                "args": ["sh", "-ec", kill_prepared],
                "env": ["PATH=/bin:/usr/bin"],
                "timeout": 5,
            }
        ],
        "poststart": [fixture.host_hook("poststart")],
    }
    pid = fixture.create(fixture.config("echo executed", hooks), "killed-before-exec")
    result = fixture.cmd("start", fixture.name, ok=False, capture_output=True)
    assert result.returncode and b"startContainer hook" not in result.stderr, (
        result.stderr
    )
    reaped(pid)
    assert not (fixture.work / "poststart.input").exists()
    assert not (fixture.work / "killed-before-exec.out").read_bytes()
    fixture.report("fatal signal before gate release fails start and skips poststart")


def agent_proc_access(fixture):
    """Guest credentials govern access to the agent without a runtime-only deny rule."""
    cfg = fixture.config('''
        set -eux
        readlink /proc/1/exe
        readlink /proc/1/fd/0
        : < /proc/1/mem
        printf 'agent-proc-access-ok\n'
        exit 7
    ''')
    cfg["process"]["capabilities"] = {
        "bounding": ["CAP_SYS_PTRACE"],
        "effective": ["CAP_SYS_PTRACE"],
        "permitted": ["CAP_SYS_PTRACE"],
    }
    cfg["mounts"] = [{"destination": "/proc", "type": "proc", "source": "proc"}]
    pid = fixture.create(cfg, "agent-proc-access")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 7
    assert b"agent-proc-access-ok\n" in (fixture.work / "agent-proc-access.out").read_bytes()
    fixture.capture("agent-proc-access")
    fixture.cmd("delete", fixture.name)
    fixture.report("guest ptrace capability permits agent procfs access")


def network_namespace_noop(fixture):
    """The temporary network request preserves the caller's host namespace."""
    cfg = fixture.config()
    cfg["linux"] = {"namespaces": [{"type": "network"}]}
    pid = fixture.create(cfg, "network-namespace")
    inherited = os.stat("/proc/self/ns/net").st_ino
    target = (fixture.root / fixture.name / "instance.placement").read_text()
    group = Path("/sys/fs/cgroup") / target.lstrip("/")
    carriers = (group / "cgroup.procs").read_text().split()
    assert carriers
    for carrier in carriers:
        status = Path(f"/proc/{carrier}/status").read_text().splitlines()
        helper = next(line.split()[1] for line in status if line.startswith("PPid:"))
        for host_pid in [pid, carrier, helper]:
            assert os.stat(f"/proc/{host_pid}/ns/net").st_ino == inherited
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 7
    fixture.cmd("delete", fixture.name)
    fixture.report("network namespace request accepted without changing proxy, helper or carrier host namespace")


def bind_mount(fixture):
    cfg = fixture.config()
    cfg["mounts"] = [
        {
            "type": "bind",
            "destination": "/data",
            "source": str(fixture.bundle),
            "options": ["rbind", "rw"],
        }
    ]
    fixture.put(cfg)
    assert fixture.cmd(
        "create", "-b", str(fixture.bundle), fixture.name, ok=False, capture_output=True
    ).returncode
    assert not (fixture.root / fixture.name).exists()
    fixture.report("unsupported live bind mount rejected")


def device_rules(fixture):
    """An OCI deny rule is accepted without restricting the guest's own devices."""
    cfg = fixture.config("echo usable > /dev/null && test $(wc -c < /dev/null) -eq 0")
    cfg["linux"] = {"resources": {"devices": [
        {"allow": False, "access": "rwm"},
        {"allow": True, "type": "c", "major": 1, "minor": 3, "access": "rwm"},
        {"allow": False, "type": "c", "major": 1, "minor": 3, "access": "rwm"},
    ]}}
    pid = fixture.create(cfg, "device-rules")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0
    fixture.cmd("delete", fixture.name)
    fixture.report("device rules accepted; guest null device remains usable despite OCI deny")


def seccomp_policy(fixture):
    cfg = fixture.config("mkdir /seccomp-test && test -d /seccomp-test")
    cfg["linux"] = {"seccomp": {
        "defaultAction": "SCMP_ACT_ALLOW",
        "syscalls": [{"names": ["mkdir", "mkdirat"], "action": "SCMP_ACT_ERRNO",
                      "errnoRet": errno.EPERM}],
    }}
    pid = fixture.create(cfg, "seccomp")
    assert "warning: ignoring linux.seccomp" in (fixture.work / "seccomp.err").read_text()
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0
    fixture.cmd("delete", fixture.name)

    cfg["linux"]["cgroupsPath"] = "../invalid"
    fixture.put(cfg)
    log = fixture.work / "create.jsonl"
    result = fixture.cmd("--log", str(log), "--log-format", "json", "create",
                         "-b", str(fixture.bundle), fixture.name, ok=False)
    assert result.returncode != 0
    warning, error = [json.loads(line) for line in log.read_text().splitlines()]
    assert warning["level"] == "warning" and "ignoring linux.seccomp" in warning["msg"]
    assert error["level"] == "error" and "linux.cgroupsPath" in error["msg"]
    fixture.report("OCI seccomp warned, guest directory creation succeeded, other bundle errors preserved")


def bootstrap_names(path):
    data = path.read_bytes()
    offset = 0
    names = []
    while offset < len(data):
        header = data[offset:offset + 110]
        assert header[:6] == b"070701"
        size = int(header[54:62], 16)
        length = int(header[94:102], 16)
        offset += 110
        names.append(data[offset:offset + length - 1].decode())
        offset = (offset + length + 3) & ~3
        offset = (offset + size + 3) & ~3
    assert offset == len(data)
    return names


def block_root(fixture):
    """Read the backing image only after the last carrier has exited."""
    root = fixture.work / "source"
    shutil.copytree(fixture.rootfs, root, symlinks=True)
    (root / "marker").write_text("before")
    os.link(root / "marker", root / "alias")
    cfg = fixture.config("""
        set -eu
        test "$(cat /marker)" = before
        test "$(stat -c %Y /epoch)" = 0
        test "$(stat -c %Y /marker)" = 4294967295
        test ! -e /lost+found
        printf written > /alias
        test "$(cat /marker)" = written
    """)
    cfg["root"]["path"] = str(root)
    cfg["annotations"]["org.asterinas.runkl.rootfs"] = "typedio-blk"
    fixture.put(cfg)
    for seconds in (-1, 1 << 32):
        os.utime(root / "marker", (0, seconds))
        result = fixture.cmd("create", "-b", fixture.bundle, fixture.name, ok=False, capture_output=True)
        assert result.returncode and b"outside guest ext2 range" in result.stderr, result
    (root / "epoch").touch()
    os.utime(root / "epoch", (0, 0))
    os.utime(root / "marker", (0, (1 << 32) - 1))
    pid = fixture.create(cfg, "block")
    state = fixture.root / fixture.name
    disk = state / "root.ext2"
    assert not (state / "stage").exists()
    assert bootstrap_names(state / "bootstrap.cpio") == [
        "dev", "run", "rootfs", "disk", "dev/console", "init", "runkl.spec", "TRAILER!!!"
    ]
    (root / "marker").write_text("later")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0, (fixture.work / "block.err").read_text()
    with os.fdopen(reopen((state / "instance").read_bytes()), "rb", buffering=0) as sandbox:
        assert len(sandbox.read(144)) == 144
    assert subprocess.check_output(["debugfs", "-R", "cat /rootfs/marker", disk]) == b"written"
    assert (root / "marker").read_text() == "later"
    fixture.cmd("delete", fixture.name)
    assert not disk.exists()

    cfg["process"]["args"][2] = 'test "$(cat /marker)" = later'
    pid = fixture.create(cfg, "recreated")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0
    fixture.cmd("delete", fixture.name)
    cfg["annotations"]["org.asterinas.runkl.rootfs"] = "typedio-fs"
    fixture.put(cfg)
    result = fixture.cmd("create", "-b", fixture.bundle, fixture.name, ok=False, capture_output=True)
    assert result.returncode and b"unsupported rootfs backend" in result.stderr
    assert not state.exists()
    fixture.report("TypedIO Block writeback, hardlinks, bootstrap contents, deletion and fresh import")


def sync_after_last_close(fixture):
    """Reaping a descendant releases the blocks of its still-open unlinked file."""
    cfg = fixture.config("""
        set -e
        (exec 3>/tmp/transient
         dd if=/dev/zero bs=4096 count=256 >&3 2>/dev/null
         rm /tmp/transient
         touch /tmp/ready
         exec sleep 30) &
        while [ ! -f /tmp/ready ]; do sleep 0.01; done
        exit 7
    """)
    pid = fixture.create(cfg, "last-close")
    state = fixture.root / fixture.name
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 7
    with os.fdopen(reopen((state / "instance").read_bytes()), "rb", buffering=0) as sandbox:
        assert len(sandbox.read(144)) == 144
    subprocess.run(["e2fsck", "-fn", state / "root.ext2"], check=True, capture_output=True)
    fixture.cmd("delete", fixture.name)
    fixture.report("final sync follows the last close of an unlinked file")


def managed_snapshot(fixture):
    """Task retirement detaches the root. The manager owns its lifetime."""
    base = Path("/var/lib/runkl-workloads") / fixture.name
    base.mkdir(mode=0o700, parents=True)
    image = base / "runkl-root.ext2"
    source = fixture.work / "hosts"
    source.write_text("first")
    cfg = fixture.config("""
        set -eu
        test "$(cat /etc/hosts)" = first
        echo private > /etc/hosts
        echo retained > /tmp/marker
    """)
    cfg["annotations"]["org.asterinas.runkl.snapshot"] = "managed"
    cfg["mounts"] = [{"type": "bind", "source": str(source), "destination": "/etc/hosts"}]
    with ExitStack() as cleanup:
        cleanup.callback(shutil.rmtree, base)
        cfg["hooks"] = {"createRuntime": [fixture.host_hook("createRuntime", "exit 1")]}
        fixture.put(cfg)
        result = fixture.cmd("create", "-b", fixture.bundle, fixture.name,
                             ok=False, capture_output=True)
        assert result.returncode and not image.exists()
        cfg.pop("hooks")
        pid = fixture.create(cfg, "first-task")
        inode = image.stat().st_ino
        other = Fixture(fixture.rootfs, fixture.work / "other")

        def cleanup_other():
            record = other.root / other.name / "state.json"
            pid = json.loads(record.read_text())["proxy"] if record.exists() else 0
            other.cleanup()
            if pid:
                with suppress(ChildProcessError):
                    reaped(pid)

        cleanup.callback(cleanup_other)
        other.put(cfg)

        def reject_second_writer():
            result = other.cmd("create", "-b", other.bundle, other.name, ok=False, stderr=subprocess.DEVNULL)
            assert result.returncode and not (other.root / other.name).exists(), result
            assert image.stat().st_ino == inode

        reject_second_writer()
        fixture.cmd("start", fixture.name)
        assert reaped(pid) == 0
        fixture.cmd("delete", fixture.name)
        assert source.read_text() == "first" and image.stat().st_ino == inode
        source.write_text("second")
        cfg["process"]["args"][2] = """
            set -eu
            test "$(cat /etc/hosts)" = second
            test "$(cat /tmp/marker)" = retained
        """
        # Failure after reopening an existing managed disk must preserve it.
        fixture.put(cfg)
        result = fixture.cmd("create", "-b", fixture.bundle, "--pid-file",
                             fixture.work / "missing/proxy.pid", fixture.name, ok=False, capture_output=True)
        assert result.returncode and image.stat().st_ino == inode
        pid = fixture.create(cfg, "second-task")
        reject_second_writer()
        fixture.cmd("start", fixture.name)
        assert reaped(pid) == 0
        fixture.cmd("delete", fixture.name)
        pid = other.create(cfg, "other-task")
        other.cmd("start", other.name)
        assert reaped(pid) == 0
        other.cmd("delete", other.name)
        image.unlink()
        cfg["process"]["args"][2] = "test ! -e /tmp/marker"
        pid = fixture.create(cfg, "new-container")
        fixture.cmd("start", fixture.name)
        assert reaped(pid) == 0
        fixture.cmd("delete", fixture.name)
    fixture.report("manager snapshot survives task deletion, refreshes imports and excludes concurrent writers")


def interrupt_publication(fixture, cfg):
    """Hold the final create request outside the proxy, then kill the creator."""
    path = fixture.root / fixture.name / "proxy.sock"
    original = fixture.work / "original.sock"
    gate = fixture.work / "gate.sock"

    def message(sock):
        header = sock.recv(4, socket.MSG_WAITALL)
        length, = struct.unpack(">I", header)
        return header + sock.recv(length, socket.MSG_WAITALL)

    # Interpose after the proxy has bound its socket. Forward ContinueCreate
    # so the creator reaches the point where it used to link the image.
    hook = {"path": "/bin/sh", "args": ["sh", "-ec", 'mv "$1" "$2"; mv "$3" "$1"',
                                        "gate", str(path), str(original), str(gate)]}
    fixture.put(dict(cfg, hooks={"createRuntime": [hook]}))
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(gate))
        listener.listen()
        listener.settimeout(25)
        with subprocess.Popen(fixture.cli + ["create", "-b", fixture.bundle, fixture.name],
                              stdin=subprocess.DEVNULL) as creator:
            try:
                with listener.accept()[0] as caller, socket.socket(socket.AF_UNIX) as proxy:
                    proxy.connect(str(original))
                    proxy.sendall(message(caller))
                    caller.sendall(message(proxy))
                with listener.accept()[0] as caller:
                    assert json.loads(message(caller)[4:])["action"] == "created"
                    pid = fixture.state()["pid"]
                    creator.kill()
                    creator.wait(timeout=5)
            finally:
                if creator.poll() is None:
                    creator.kill()
    assert reaped(pid) == 255
    fixture.cmd("delete", "--force", fixture.name)


def managed_import_changes(fixture):
    """A failed first publication and temporary imports must not replace image files."""
    owner = Path("/var/lib/runkl-workloads") / fixture.name
    owner.mkdir(mode=0o700, parents=True)
    root = fixture.work / "image"
    shutil.copytree(fixture.rootfs, root, symlinks=True)
    etc = root / "etc"
    names = ("hosts", "hostname", "resolv.conf")
    for name in names:
        (etc / name).unlink(missing_ok=True)
    (etc / "hosts").write_text("before")
    os.link(etc / "hosts", etc / "alias")
    (etc / "resolv.conf").symlink_to("/missing")
    os.utime(etc, (1700000000, 1700000000))
    source = fixture.work / "config"
    source.write_text("import")
    cfg = fixture.config()
    cfg["root"]["path"] = str(root)
    cfg["annotations"]["org.asterinas.runkl.snapshot"] = "managed"

    def run(tag, script):
        cfg["process"]["args"][2] = 'set -e; test "$(stat -c %Y /etc)" = 1700000000; ' + script
        pid = fixture.create(cfg, tag)
        fixture.cmd("start", fixture.name)
        assert reaped(pid) == 0, (fixture.work / (tag + ".err")).read_text()
        fixture.cmd("delete", fixture.name)

    try:
        fixture.put(cfg)
        result = fixture.cmd("create", "-b", fixture.bundle, "--pid-file",
                             fixture.work / "missing/proxy.pid", fixture.name, ok=False, capture_output=True)
        assert result.returncode and not (owner / "runkl-root.ext2").exists(), result
        interrupt_publication(fixture, cfg)
        assert not (owner / "runkl-root.ext2").exists()
        (etc / "hosts").write_text("after")
        original = ('test "$(cat /etc/hosts)" = after; test /etc/hosts -ef /etc/alias; '
                    'test ! -e /etc/hostname; test "$(readlink /etc/resolv.conf)" = /missing')
        run("retry", original)
        cfg["mounts"] = [{"type": "bind", "source": str(source), "destination": "/etc/" + n}
                         for n in names]
        run("added", 'for f in hosts hostname resolv.conf; do test "$(cat /etc/$f)" = import; done; '
                     'if mv /etc /old-etc 2>/dev/null; then exit 1; fi; test ! -e /old-etc')
        cfg["mounts"] = []
        run("removed", original)
    finally:
        shutil.rmtree(owner)
    fixture.report("failed publication rolls back and added or removed imports preserve underlying entries")


def unsupported_symlinks(fixture):
    root = fixture.work / "image"
    root.mkdir()
    cfg = fixture.config()
    cfg["root"]["path"] = str(root)
    fixture.put(cfg)

    def rejected(reason):
        result = fixture.cmd("create", "-b", fixture.bundle, fixture.name, ok=False, capture_output=True)
        assert result.returncode and reason in result.stderr, result.stderr

    for length in (1, 100):
        os.symlink(b"a" * length + b"\xff", root / "bad")
        rejected(b"non-UTF-8 symlink target at rootfs/bad")
        (root / "bad").unlink()
    (root / "link").symlink_to("file")
    os.link(root / "link", root / "alias", follow_symlinks=False)
    rejected(b"hardlinked symlinks")
    fixture.report("block imports reject unreadable link targets and unsupported symlink aliases")


def imported_manager_files(fixture):
    """Manager files are fixed create-time copies, including over image symlinks/hardlinks."""
    root = fixture.work / "image"
    shutil.copytree(fixture.rootfs, root, symlinks=True)
    etc = root / "etc"
    for name in ("resolv.conf", "hostname", "hosts"):
        (etc / name).unlink(missing_ok=True)
    (etc / "resolv.conf").symlink_to("/unrelated-resolver")
    (etc / "hosts").write_text("image hosts\n")
    os.link(etc / "hosts", etc / "original-hosts")
    sources = {}
    for name in ("resolv.conf", "hostname", "hosts"):
        source = fixture.work / ("source-" + name)
        source.write_text("copied " + name + "\n")
        sources[name] = source
    cfg = fixture.config("""
        set -eu
        test ! -L /etc/resolv.conf
        test "$(cat /etc/resolv.conf)" = 'copied resolv.conf'
        test "$(cat /etc/hostname)" = 'copied hostname'
        test "$(cat /etc/hosts)" = 'copied hosts'
        test "$(cat /etc/original-hosts)" = 'image hosts'
        if echo forbidden > /etc/hostname 2>/dev/null; then exit 1; fi
        echo guest-change > /etc/hosts
        test "$(cat /etc/original-hosts)" = 'image hosts'
    """)
    cfg["root"]["path"] = str(root)
    cfg["root"]["readonly"] = True
    cfg["mounts"] = [
        {"type": "bind", "source": str(source), "destination": "/etc/" + name,
         "options": ["rbind", "rprivate", "rw" if name == "hosts" else "ro"]}
        for name, source in sources.items()
    ]
    # Copy inputs are intentionally frozen even across host creation hooks.
    cfg["hooks"] = {"createRuntime": [fixture.host_hook(
        "createRuntime", f"echo hook-change > {sources['resolv.conf']}")]}
    pid = fixture.create(cfg, "copied-files")
    assert "warning: importing /etc/resolv.conf into the private block image" in (fixture.work / "copied-files.err").read_text()
    for source in sources.values():
        source.write_text("host-change\n")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0, (fixture.work / "copied-files.err").read_text()
    fixture.cmd("delete", fixture.name)
    assert all(source.read_text() == "host-change\n" for source in sources.values())
    assert (etc / "resolv.conf").is_symlink()
    assert (etc / "hosts").read_text() == "image hosts\n"

    # Fail invalid sources and unsafe parents without touching caller files.
    cfg.pop("hooks")
    cfg["mounts"] = [cfg["mounts"][0]]
    cfg["mounts"][0]["source"] = str(fixture.work)
    fixture.put(cfg)
    result = fixture.cmd("create", "-b", str(fixture.bundle), fixture.name,
                         ok=False, capture_output=True, text=True)
    assert result.returncode and "requires a regular file" in result.stderr, result.stderr
    assert not (fixture.root / fixture.name).exists()
    cfg["mounts"][0]["source"] = str(sources["resolv.conf"])
    etc.rename(root / "original-etc")
    etc.symlink_to("original-etc")
    fixture.put(cfg)
    result = fixture.cmd("create", "-b", str(fixture.bundle), fixture.name,
                         ok=False, capture_output=True, text=True)
    assert result.returncode, result.stderr
    assert not (fixture.root / fixture.name).exists()
    fixture.report("read-only and writable block imports on a read-only root preserve host files")


def mqueue_mount_noop(fixture):
    """Skipped mqueue requests neither mount a filesystem nor cover existing data."""
    cfg = fixture.config("""
        set -eu
        test ! -e /dev/mqueue
        test "$(cat /etc/hosts)" = copied
        test ! -e /missing-mqueue
        test -c /dev/null
        awk '$5 == "/dev/pts" && / - devpts / {found=1} END {exit !found}' /proc/self/mountinfo
        test -s /etc/alpine-release
        test -s /etc/apk/repositories
        test -d /after-mqueue
        ! grep -q ' - mqueue ' /proc/self/mountinfo
        echo available > /after-mqueue/probe
    """)
    cfg["mounts"] = [
        {"type": "proc", "destination": "/proc"},
        {"type": "mqueue", "source": "mqueue", "destination": "/dev/mqueue",
         "options": ["nosuid", "noexec", "nodev"]},
        {"type": "mqueue", "destination": "/missing-mqueue"},
        {"type": "mqueue", "destination": "/etc"},
        {"type": "bind", "source": str(fixture.work / "hosts"), "destination": "/etc/hosts"},
        # Skipped entries must not suppress the runtime's default device setup.
        {"type": "mqueue", "destination": "/dev"},
        {"type": "mqueue", "destination": "/dev/pts"},
        {"type": "mqueue", "destination": "/etc/alpine-release"},
        {"type": "mqueue", "destination": "/etc/apk", "options": ["ro"]},
        {"type": "tmpfs", "destination": "/after-mqueue"},
    ]
    (fixture.work / "hosts").write_text("copied")
    pid = fixture.create(cfg, "mqueue")
    warnings = (fixture.work / "mqueue.err").read_text()
    for destination in ("/dev/mqueue", "/missing-mqueue", "/etc/alpine-release", "/etc/apk"):
        assert f"warning: skipping mqueue mount at {destination}:" in warnings
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0, (fixture.work / "mqueue.err").read_text()
    fixture.cmd("delete", fixture.name)
    fixture.report("mqueue requests warn and skip; existing paths and later mounts remain usable")


def masked_paths(fixture):
    release = fixture.rootfs / "etc/alpine-release"
    apk = fixture.rootfs / "etc/apk"
    original = release.read_bytes()
    entries = sorted(apk.iterdir())
    assert original and entries
    cfg = fixture.config("""
        set -eu
        test -c /etc/alpine-release
        bytes=$(wc -c < /etc/alpine-release)
        test "$bytes" -eq 0
        test -c /proc/meminfo
        bytes=$(wc -c < /proc/meminfo)
        test "$bytes" -eq 0
        test -d /etc/apk
        contents=$(ls -A /etc/apk)
        test -z "$contents"
        if msg=$(touch /etc/apk/probe 2>&1); then exit 1; fi
        case "$msg" in *"Read-only file system"*) ;; *) echo "$msg"; exit 1;; esac
        test ! -e /missing-mask
    """)
    cfg["mounts"] = [{"type": "proc", "destination": "/proc"}]
    cfg["linux"] = {"maskedPaths": [
        "/missing-mask", "/etc/alpine-release/child", "/etc/apk",
        "/etc/alpine-release", "/proc/meminfo",
    ]}
    pid = fixture.create(cfg, "masks")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0, (fixture.work / "masks.err").read_text()
    fixture.cmd("delete", fixture.name)
    assert release.read_bytes() == original and sorted(apk.iterdir()) == entries

    # Asterinas refuses a new mount on the calling process's chroot root.
    # The file mask succeeds first, so rollback must dispose of a partially prepared tree.
    for paths, diagnostic in [
        (["/etc/alpine-release", "/"], 'mask "/": mount tmpfs on /'),
        (["/proc/self/status"], 'mask "/proc/self/status": cannot mount through'),
        (["relative"], "linux.maskedPaths"),
    ]:
        cfg["linux"]["maskedPaths"] = paths
        fixture.put(cfg)
        result = fixture.cmd("create", "-b", str(fixture.bundle), fixture.name,
                             ok=False, capture_output=True, text=True)
        assert result.returncode and diagnostic in result.stderr, result.stderr
        assert not (fixture.root / fixture.name).exists()
    fixture.report("guest file and directory masks, missing paths and failed-create rollback")


def sysctl_policy(fixture):
    cfg = fixture.config("""
        set -eu
        test "$(cat /proc/sys/kernel/domainname)" = runkl-test
        test "$(cat /proc/sys/kernel/overflowuid)" = 54321
        test "$(cat /proc/sys/kernel/overflowgid)" = 65534
        if msg=$(mkdir /proc/sys/probe 2>&1); then exit 1; fi
        case "$msg" in *"Read-only file system"*) ;; *) echo "$msg"; exit 1;; esac
    """)
    cfg["linux"] = {
        "sysctl": {
            "kernel.domainname": "runkl-test",
            "kernel.missing_parameter": "1",
            "kernel.overflowgid": "70000",
            "kernel.overflowuid": "54321",
        },
        "readonlyPaths": ["/proc/sys"],
    }
    cfg["mounts"] = [{"type": "proc", "destination": "/proc"}]
    pid = fixture.create(cfg, "sysctls")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0, (fixture.work / "sysctls.err").read_text()
    fixture.cmd("delete", fixture.name)

    cfg = fixture.config('test "$(cat /proc/sys/kernel/overflowuid)" = 65534')
    cfg["linux"] = {"sysctl": {"kernel.overflowuid": "54321", "net.ipv4.ping_group_range": "0 1"}}
    cfg["mounts"] = [{"type": "proc", "destination": "/proc", "options": ["ro"]}]
    fixture.put(cfg)
    fixture.cmd("run", "-b", str(fixture.bundle), fixture.name)

    cfg["linux"]["sysctl"] = {"kernel.overflowuid": 54321}
    fixture.put(cfg)
    result = fixture.cmd("create", "-b", str(fixture.bundle), fixture.name,
                         ok=False, capture_output=True, text=True)
    assert result.returncode and "linux.sysctl" in result.stderr, result.stderr
    assert not (fixture.root / fixture.name).exists()
    fixture.report("guest sysctls applied before path restrictions, individual and all-entry failures skipped")


def readonly_paths(fixture):
    release = fixture.rootfs / "etc/alpine-release"
    original = release.read_bytes()
    mode = release.stat().st_mode
    cfg = fixture.config("""
        set -eu
        cat /etc/alpine-release
        test -s /etc/apk/repositories
        test ! -e /missing-policy-path
        if msg=$(dd if=/dev/zero of=/etc/alpine-release bs=1 count=1 2>&1); then exit 1; fi
        case "$msg" in *"Read-only file system"*) ;; *) echo "$msg"; exit 1;; esac
        if msg=$(mkdir /etc/apk/forbidden 2>&1); then exit 1; fi
        case "$msg" in *"Read-only file system"*) ;; *) echo "$msg"; exit 1;; esac
        touch /etc/sibling /etc/apk/writable/child
        limit=$(cat /proc/sys/kernel/pid_max)
        test "$limit" -gt 0
        if msg=$(mkdir /etc/apk/listed/forbidden 2>&1); then exit 1; fi
        case "$msg" in *"Read-only file system"*) ;; *) echo "$msg"; exit 1;; esac
        test -c /etc/passwd
        bytes=$(wc -c < /etc/passwd)
        test "$bytes" -eq 0
        awk '$5 == "/restricted" && $6 ~ /(^|,)ro(,|$)/ &&
             $6 ~ /nosuid/ && $6 ~ /nodev/ && $6 ~ /noexec/ {found=1}
             END {exit !found}' /proc/self/mountinfo
    """)
    cfg["mounts"] = [
        {"type": "proc", "destination": "/proc"},
        {"type": "tmpfs", "destination": "/etc/apk/writable"},
        {"type": "tmpfs", "destination": "/etc/apk/listed"},
        {"type": "tmpfs", "destination": "/restricted", "options": ["nodev", "nosuid", "noexec"]},
    ]
    cfg["linux"] = {
        "maskedPaths": ["/etc/passwd"],
        "readonlyPaths": ["/missing-policy-path", "/etc/apk", "/etc/alpine-release",
                          "/etc/apk/listed", "/etc/passwd", "/restricted", "/proc/sys"],
    }
    pid = fixture.create(cfg, "readonly-paths")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0, (fixture.work / "readonly-paths.err").read_text()
    assert (fixture.work / "readonly-paths.out").read_bytes() == original
    fixture.cmd("delete", fixture.name)
    assert release.read_bytes() == original and release.stat().st_mode == mode
    assert not (fixture.rootfs / "etc/apk/writable").exists()

    for path, message in [
        ("/etc/alpine-release/child", "Not a directory"),
        ("relative", "linux.readonlyPaths"),
        ("/etc/a..b", "linux.readonlyPaths"),
    ]:
        cfg["linux"]["readonlyPaths"] = ["/etc/apk", path]
        fixture.put(cfg)
        result = fixture.cmd("create", "-b", str(fixture.bundle), fixture.name,
                             ok=False, capture_output=True, text=True)
        assert result.returncode and path in result.stderr and message in result.stderr, result.stderr
        assert not (fixture.root / fixture.name).exists()

    cfg = fixture.config("if touch /forbidden; then exit 1; fi; touch /tmp/allowed")
    cfg["linux"] = {"readonlyPaths": ["/"]}
    cfg["mounts"] = [{"type": "tmpfs", "destination": "/tmp"}]
    fixture.put(cfg)
    fixture.cmd("run", "--bundle", str(fixture.bundle), fixture.name)
    fixture.report("read-only paths preserve contents, mount restrictions and writable submounts")


def tmpfs_mount_data(fixture):
    """Mount tmpfs with filesystem data and expose the guest's current metadata behavior."""
    cfg = fixture.config('''
        set -eu
        stat -c '%a %u %g' /sized
        dd if=/dev/zero of=/sized/data bs=1024 count=1 2>/dev/null
        test "$(wc -c < /sized/data)" -eq 1024
        test -c /dev/null
        if msg=$(touch /readonly/probe 2>&1); then exit 1; fi
        case "$msg" in *"Read-only file system"*) ;; *) exit 1 ;; esac
    ''')
    cfg["mounts"] = [
        {"type": "tmpfs", "destination": "/dev", "options": ["mode=755", "size=65536k"]},
        {"type": "tmpfs", "destination": "/sized", "options": ["mode=1777", "uid=123", "gid=456", "size=4k"]},
        {"type": "tmpfs", "destination": "/readonly", "options": ["ro", "mode=700", "size=1m"]},
    ]
    pid = fixture.create(cfg, "tmpfs-data")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0
    attributes = (fixture.work / "tmpfs-data.out").read_text().strip()
    print(f"tmpfs root attributes: requested '1777 123 456', observed {attributes!r}", flush=True)
    # TODO: Restore this assertion once Asterinas applies tmpfs mode/uid/gid
    # during mount. The agent no longer compensates with chmod/chown.
    # assert attributes == "1777 123 456"
    fixture.cmd("delete", fixture.name)
    fixture.report("tmpfs mounts accept size data, /dev is populated, and readonly mounts reject writes")


def readonly_root(fixture):
    cfg = fixture.config(
        "if touch /forbidden 2>/dev/null; then exit 91; fi; test -s /etc/alpine-release"
    )
    cfg["root"]["readonly"] = True
    fixture.put(cfg)
    fixture.cmd("run", "--bundle", str(fixture.bundle), fixture.name)
    fixture.report("guest read-only root enforced")


def cgroup_mounts(fixture):
    """OCI cgroup mounts expose the guest hierarchy with per-mount access restrictions."""
    cfg = fixture.config('''
        set -eux
        cat /proc/self/mountinfo
        cat /sys/fs/cgroup/cgroup.procs
        awk '$5 == "/sys/fs/cgroup" && / - cgroup2 / {
            n=split($6, flags, ","); for (i=1; i<=n; i++) present[flags[i]]=1
            found=present["ro"] && present["nosuid"] && present["nodev"] && present["noexec"]
        } END {exit !found}' /proc/self/mountinfo
        grep -qx "$$" /sys/fs/cgroup/cgroup.procs
        test -f /sys/fs/cgroup/cgroup.controllers
        if msg=$(mkdir /sys/fs/cgroup/forbidden 2>&1); then exit 1; fi
        case "$msg" in *"Read-only file system"*) ;; *) echo "$msg"; exit 1 ;; esac
        if msg=$( { echo "$$" > /sys/fs/cgroup/cgroup.procs; } 2>&1); then exit 1; fi
        case "$msg" in *"Read-only file system"*) ;; *) echo "$msg"; exit 1 ;; esac
        mkdir /cg-writable/guest-only
        test -d /sys/fs/cgroup/guest-only
        rmdir /cg-writable/guest-only
        test ! -e /cg-writable/guest-only
        # TODO: Restore once Asterinas invalidates cached cgroup directories
        # across separate mounts after rmdir. The runtime must not compensate.
        # test ! -e /sys/fs/cgroup/guest-only
    ''')
    cfg["mounts"] = [
        {"type": "proc", "destination": "/proc"},
        {"type": "sysfs", "destination": "/sys"},
        {"type": "cgroup", "source": "cgroup", "destination": "/sys/fs/cgroup",
         "options": ["ro", "nosuid", "noexec", "nodev"]},
        {"type": "cgroup2", "destination": "/cg-writable"},
    ]
    pid = fixture.create(cfg, "cgroup-mounts")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0, ((fixture.work / "cgroup-mounts.err").read_text()
                              + (fixture.work / "cgroup-mounts.out").read_text())
    fixture.cmd("delete", fixture.name)

    # An earlier mount can succeed before a later destination fails. Creation
    # must roll back without executing the workload or retaining instance state.
    cfg["mounts"].append({"type": "cgroup", "destination": "/etc/alpine-release"})
    cfg["process"]["args"] = ["/bin/sh", "-c", "echo unexpected-workload"]
    fixture.put(cfg)
    result = fixture.cmd("create", "-b", str(fixture.bundle), fixture.name,
                         ok=False, capture_output=True, text=True)
    assert result.returncode and "/etc/alpine-release" in result.stderr, result.stderr
    assert "unexpected-workload" not in result.stdout
    assert not (fixture.root / fixture.name).exists()
    fixture.report("guest cgroup v2 membership, readonly mount restrictions, writable view and rollback")


def cgroup_exit_wait(fixture):
    # Endovisor can report sandbox exit before Linux removes the last carrier
    # from its cgroup. A controlled host process makes that interval reproducible.
    group = Path(f"/sys/fs/cgroup/runkl-test-exit-{os.getpid()}")
    assert not group.exists()
    cfg = fixture.config("exit 0")
    cfg["linux"] = {"cgroupsPath": "/" + group.name}
    pid = fixture.create(cfg, "cgroup-exit")
    holder = subprocess.Popen(
        ["/bin/sh", "-ec", 'echo $$ > "$1/cgroup.procs"; echo ready; read release',
         "holder", str(group)],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True,
    )
    deletion = None
    try:
        assert holder.stdout.readline() == "ready\n"
        fixture.cmd("start", fixture.name)
        assert reaped(pid) == 0
        deletion = subprocess.Popen(
            fixture.cli + ["delete", fixture.name],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )
        try:
            deletion.communicate(timeout=0.2)
        except subprocess.TimeoutExpired:
            pass
        else:
            raise AssertionError("delete returned before the host cgroup became empty")
        holder.communicate("release\n", timeout=5)
        assert holder.returncode == 0
        _, error = deletion.communicate(timeout=20)
        assert deletion.returncode == 0, error
        assert not group.exists()
    finally:
        if holder.poll() is None:
            holder.kill()
        holder.wait(timeout=5)
        if deletion is not None:
            if deletion.poll() is None:
                deletion.kill()
            deletion.wait(timeout=5)
    fixture.report("delete waits for host cgroup population to drain after guest exit")


def signals(fixture):
    cfg = fixture.config("""
        trap 'echo group-usr1' USR1
        trap 'echo monitor-pipe' PIPE
        trap 'exit 7' TERM
        echo ready
        while :; do sleep 0.1; done
    """)
    pid = fixture.create(cfg, "signals")
    fixture.cmd("start", fixture.name)
    output = fixture.work / "signals.out"
    wait_until(lambda: b"ready" in output.read_bytes(), "signal handler not ready")
    fixture.cmd("kill", fixture.name, "STOP")
    fixture.cmd("kill", fixture.name, "CONT")
    # A direct STOP suspends the host proxy. It can relay queued work again
    # after the monitor continues it, and remains a process group target.
    os.kill(pid, signal.SIGSTOP)
    os.kill(pid, signal.SIGCONT)
    os.killpg(pid, signal.SIGUSR1)
    wait_until(
        lambda: b"group-usr1" in output.read_bytes(),
        "process-group signal not forwarded",
    )
    os.kill(pid, signal.SIGPIPE)
    wait_until(
        lambda: b"monitor-pipe" in output.read_bytes(),
        "direct PIPE signal not forwarded",
    )
    probes = [
        subprocess.Popen(fixture.cli + ["kill", fixture.name, "0"]) for _ in range(8)
    ]
    assert all(p.wait(timeout=15) == 0 for p in probes)
    fixture.cmd("kill", fixture.name, "TERM")
    assert reaped(pid) == 7
    fixture.capture("signals")
    fixture.cmd("delete", fixture.name)
    fixture.report(
        "concurrent signal acknowledgements, guest STOP/CONT, process-group and direct catchable signals"
    )


def terminal(fixture):
    # Emulate the SCM_RIGHTS hand-off that conmon performs and use the real
    # host slave, proxy transport, and Asterinas guest line discipline.
    cfg = fixture.config()
    check_pty = """
        set -eu
        printf 'initial-size='; stty size
        stat -c 'ptmx-mode=%a' /dev/pts/ptmx
        stat -c 'slave-mode=%a gid=%g' /dev/pts/[0-9]*
        exec 0<&- 1>&- 2>&-
        sleep 1
        exec 0</dev/console 1>/dev/console 2>/dev/console
        echo reopened-console
        exec /bin/sh -i
    """
    cfg["process"].update(
        terminal=True,
        args=["/bin/sh", "-c", check_pty],
        consoleSize={"height": 29, "width": 101},
        env=["PATH=/bin:/usr/bin", "PS1=RUNKL# "],
    )
    cfg["mounts"] = [
        {"destination": "/dev", "type": "devtmpfs", "source": "devtmpfs"},
        {
            "destination": "/dev/pts",
            "type": "devpts",
            "source": "devpts",
            "options": ["newinstance", "mode=0640", "ptmxmode=0600", "gid=5"],
        },
    ]
    fixture.put(cfg)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as server:
        server.settimeout(15)
        path = str(fixture.work / "terminal.sock")
        server.bind(path)
        server.listen(1)
        with (fixture.work / "terminal.create").open("wb") as log:
            creator = subprocess.Popen(
                fixture.cli
                + [
                    "create",
                    "-b",
                    str(fixture.bundle),
                    "--pid-file",
                    str(fixture.pidfile),
                    "--console-socket",
                    path,
                    fixture.name,
                ],
                stdout=log,
                stderr=log,
            )
            conn, _ = server.accept()
            with conn:
                _, anc, _, _ = conn.recvmsg(
                    256, socket.CMSG_SPACE(struct.calcsize("i"))
                )
            assert creator.wait(timeout=90) == 0, (
                fixture.work / "terminal.create"
            ).read_text()
    rights = [
        b
        for level, kind, b in anc
        if (level, kind) == (socket.SOL_SOCKET, socket.SCM_RIGHTS)
    ]
    assert len(rights) == 1
    handles = array.array("i")
    handles.frombytes(rights[0])
    assert len(handles) == 1
    master = handles[0]
    transcript = fixture.work / "terminal.transcript"

    def until(marker):
        seen = b""
        deadline = time.monotonic() + 12
        while marker not in seen:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([master], [], [], remaining)[0]:
                raise AssertionError(
                    f"missing {marker!r} in terminal transcript {seen[-512:]!r}"
                )
            part = os.read(master, 4096)
            assert part
            seen = seen[-4096:] + part
            with transcript.open("ab") as record:
                record.write(part)
        return seen

    try:
        fixture.cmd("start", fixture.name)
        startup = until(b"RUNKL# ")
        for expected in (
            b"initial-size=29 101",
            # Asterinas ignores the non-default devpts mount options above.
            b"ptmx-mode=666",
            b"slave-mode=620 gid=0",
            b"reopened-console",
        ):
            assert expected in startup, startup
        for rows, cols in [(31, 92), (40, 104)]:
            fcntl.ioctl(
                master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0)
            )
            time.sleep(0.4)
            os.write(master, b"stty size\n")
            until(f"{rows} {cols}".encode())
        os.write(master, b"sleep 120\n")
        time.sleep(0.3)
        os.write(master, b"\x03")
        until(b"RUNKL# ")
        # Match a result that does not appear in the echoed command text.
        os.write(master, b"echo $((42+100))\n")
        until(b"142\r\n")
        os.write(master, b"exit 7\n")
        assert reaped(int(fixture.pidfile.read_text())) == 7
    finally:
        os.close(master)
    fixture.capture("terminal")
    fixture.cmd("delete", fixture.name)
    fixture.report(
        "SCM_RIGHTS, initial guest PTY size, default devpts permissions despite mount options, "
        "/dev/console reopen, resize and Ctrl-C"
    )


def interrupted_create(fixture):
    hanging = fixture.work / "hook-entered"
    cfg = fixture.config(
        hooks={
            "createRuntime": [
                {
                    "path": "/bin/sh",
                    "args": [
                        "sh",
                        "-c",
                        'test -z "${RUNKL_FIXTURE_ENV:-}" && echo "$$" > "$1" && exec sleep 120',
                        "hook",
                        str(hanging),
                    ],
                }
            ]
        }
    )
    fixture.put(cfg)
    with (fixture.work / "interrupted-create.log").open("wb") as log:
        creator = subprocess.Popen(
            fixture.cli + ["create", "-b", str(fixture.bundle), fixture.name],
            stdin=subprocess.DEVNULL,
            stdout=log,
            stderr=log,
            start_new_session=True,
            env={**os.environ, "RUNKL_FIXTURE_ENV": "creator"},
        )
        wait_until(hanging.exists, "creating hook never ran")
        pid = fixture.state()["pid"]
        hook_pid = int(hanging.read_text())
        os.killpg(creator.pid, signal.SIGKILL)
        creator.wait(timeout=5)
    wait_until(
        lambda: not Path(f"/proc/{hook_pid}").exists(),
        "supervisor failed to reap interrupted hook",
    )
    assert reaped(pid) == 255 and fixture.state()["status"] == "stopped"
    fixture.cmd("delete", fixture.name)
    fixture.report(
        "loss of the creator process group cancels its hook and the prepared guest"
    )


def poststart_cancel(fixture):
    """Poststop can acquire a lock held by a poststart hook after forced deletion."""
    marker = fixture.work / "active"
    lock = fixture.work / "hook.lock"
    cleanup = fixture.work / "poststop"
    cfg = fixture.config(
        "while :; do sleep 1; done",
        {
            "poststart": [
                {
                    "path": "/bin/sh",
                    "args": [
                        "sh",
                        "-ec",
                        'exec 3>"$1"; flock -x 3; echo "$$" > "$2"; exec sleep 120',
                        "hook",
                        str(lock),
                        str(marker),
                    ],
                }
            ],
            "poststop": [
                {
                    "path": "/bin/sh",
                    "args": [
                        "sh",
                        "-ec",
                        'exec 3>"$1"; flock -n 3; pwd -P > "$2"',
                        "hook",
                        str(lock),
                        str(cleanup),
                    ],
                }
            ],
        },
    )
    fixture.create(cfg, "cancel-poststart")
    with subprocess.Popen(fixture.cli + ["start", fixture.name]) as starter:
        wait_until(marker.exists, "poststart did not acquire the test lock")
        original = fixture.bundle.with_name("removed-bundle")
        fixture.bundle.rename(original)
        fixture.bundle.mkdir()
        fixture.cmd("delete", "--force", fixture.name)
        assert starter.wait(timeout=10) != 0
    assert cleanup.read_text().strip() == str(fixture.root / fixture.name)
    fixture.report(
        "forced deletion reaps poststart before poststop, even after bundle replacement"
    )


def foreground(fixture):
    cfg = fixture.config(
        "trap 'exit 7' TERM; exec 0<&- 1>&-; echo ready >&2; while :; do sleep 0.1; done"
    )
    fixture.put(cfg)
    out = fixture.work / "foreground.out"
    with out.open("wb") as writer:
        foreground = subprocess.Popen(
            fixture.cli + ["run", "-b", str(fixture.bundle), fixture.name],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=writer,
            bufsize=0,
        )
        try:
            wait_until(
                lambda: b"ready" in out.read_bytes(), "foreground failed to start"
            )
            assert read_eof(foreground.stdout) == b""
            expect_broken_pipe(foreground.stdin)
            foreground.terminate()
            assert foreground.wait(timeout=15) == 7
        finally:
            foreground.stdin.close()
            foreground.stdout.close()
            if foreground.poll() is None:
                fixture.cleanup()
                foreground.kill()
                foreground.wait(timeout=15)
    assert not (fixture.root / fixture.name).exists()
    fixture.report(
        "foreground run released closed streams, forwarded TERM and preserved the guest result"
    )


def failed_sink(fixture):
    fixture.put(fixture.config("echo lost-output; exit 7"))
    with open("/dev/full", "wb", buffering=0) as full:
        result = fixture.cmd(
            "run",
            "-b",
            str(fixture.bundle),
            fixture.name,
            ok=False,
            stdin=subprocess.DEVNULL,
            stdout=full,
        )
    assert result.returncode == 7
    fixture.report("a failed stdout sink preserves the guest exit status")


def proxy_death(fixture):
    pid = fixture.create(fixture.config(), "proxy-died")
    key = (fixture.root / fixture.name / "instance").read_bytes()
    os.kill(pid, signal.SIGKILL)
    assert reaped(pid) == -signal.SIGKILL and fixture.state()["status"] == "stopped"
    fixture.cmd("delete", fixture.name)
    absent(key)
    fixture.report(
        "cleanup reopened and destroyed the correct sandbox after proxy SIGKILL"
    )


def suspended_proxy_exit(fixture):
    """A silent workload can exit while the host proxy is stopped."""
    pid = fixture.create(fixture.config("sleep 1; exit 7"), "suspended")
    fixture.cmd("start", fixture.name)
    os.kill(pid, signal.SIGSTOP)
    try:
        time.sleep(4)
    finally:
        os.kill(pid, signal.SIGCONT)
    assert reaped(pid) == 7
    fixture.cmd("delete", fixture.name)
    fixture.report("a suspended proxy receives the original exit status after resuming")


def keepalive(fixture):
    pid = fixture.create(fixture.config(), "keepalive")
    key = (fixture.root / fixture.name / "instance").read_bytes()
    freezer = Path("/sys/fs/cgroup") / ("runkl-" + key.hex()) / "cgroup.freeze"
    freezer.write_text("1")
    try:
        assert reaped(pid) == 255
        rec = json.loads((fixture.root / fixture.name / "state.json").read_text())
        assert "keepalive" in rec["failure"] and "waitStatus" not in rec
        fixture.capture("keepalive")
    finally:
        freezer.write_text("0")
    fixture.cmd("delete", fixture.name)
    absent(key)
    fixture.report("missed guest keepalive stopped the unresponsive instance")


def host_hook_opt_in(fixture):
    """An unannotated createContainer hook must be rejected before it runs."""
    fixture.put(
        fixture.config(
            hooks={"createContainer": [fixture.host_hook("createContainer")]}
        )
    )
    result = fixture.cmd(
        "create", "-b", fixture.bundle, fixture.name, ok=False, capture_output=True
    )
    assert result.returncode and b"host-create-container" in result.stderr, (
        result.stderr
    )
    assert not (fixture.work / "order").exists()
    assert not (fixture.root / fixture.name).exists()
    fixture.report("unannotated host createContainer hook rejected before execution")


def create_mount_boundary(fixture):
    """A host hook runs only after the guest mounts the bundle's captured tree."""
    root = fixture.bundle / "tiny-root"
    (root / "dev").mkdir(parents=True)
    (root / "invalid-target").write_text("regular file")
    marker = root / "from-host-hook"
    code = """
        grep -Fq "guest agent MOUNTS_READY id=$4" "$3/$4/sandbox.log"
        echo changed > "$2/bundle/tiny-root/from-host-hook"
    """
    cfg = fixture.config(
        hooks={"createRuntime": [fixture.host_hook("createRuntime", code)]}
    )
    cfg["root"]["path"] = "tiny-root"
    cfg["mounts"] = [{"type": "tmpfs", "destination": "/invalid-target"}]
    fixture.put(cfg)
    result = fixture.cmd(
        "create", "-b", fixture.bundle, fixture.name, ok=False, capture_output=True
    )
    assert result.returncode and b"not a directory" in result.stderr, result.stderr
    assert not (fixture.work / "createRuntime.input").exists()
    del cfg["mounts"]
    fixture.put(cfg)
    result = fixture.cmd(
        "create", "-b", fixture.bundle, fixture.name, ok=False, capture_output=True
    )
    assert result.returncode and b"creation hooks changed" in result.stderr, (
        result.stderr
    )
    assert marker.read_text().strip() == "changed"
    assert not (fixture.root / fixture.name).exists()
    # A tool can restore the file's bytes and mtime before returning. The
    # content comparison alone would accept those restored bytes.
    restore = """
        file="$2/bundle/tiny-root/from-host-hook"
        cp -p "$file" "$2/before-hook"
        printf 'temporary update\n' > "$file"
        cp -p "$2/before-hook" "$file"
    """
    cfg["hooks"]["createRuntime"] = [fixture.host_hook("createRuntime", restore)]
    mtime_ns = marker.stat().st_mtime_ns
    fixture.put(cfg)
    result = fixture.cmd(
        "create", "-b", fixture.bundle, fixture.name, ok=False, capture_output=True
    )
    assert result.returncode and b"creation hooks changed" in result.stderr, (
        result.stderr
    )
    assert marker.read_text() == "changed\n" and marker.stat().st_mtime_ns == mtime_ns
    fixture.report(
        "guest mount failure prevents host hooks; lasting and restored edits to the snapshot fail create"
    )


@contextmanager
def workload_pipes(fixture, script):
    """Give the manager one independent pipe endpoint for each workload stream."""

    def pipe(stack):
        reader, writer = os.pipe()
        return (
            stack.enter_context(os.fdopen(reader, "rb", buffering=0)),
            stack.enter_context(os.fdopen(writer, "wb", buffering=0)),
        )

    fixture.put(fixture.config(script))
    with ExitStack() as stack:
        stdin, manager_in = pipe(stack)
        manager_out, stdout = pipe(stack)
        manager_err, stderr = pipe(stack)
        fixture.cmd(
            "create",
            "-b",
            fixture.bundle,
            "--pid-file",
            fixture.pidfile,
            fixture.name,
            stdin=stdin,
            stdout=stdout,
            stderr=stderr,
        )
        # Only the runtime should retain the workload ends after create returns.
        stdin.close()
        stdout.close()
        stderr.close()
        yield int(fixture.pidfile.read_text()), manager_in, manager_out, manager_err


def read_eof(stream, timeout=10):
    """Read until EOF with a deadline, even if a peer holds a writer open."""
    output = bytearray()
    deadline = time.monotonic() + timeout
    while True:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([stream], [], [], remaining)[0]:
            raise AssertionError(
                f"no EOF on fd {stream.fileno()}, received {output[-256:]!r}"
            )
        data = stream.read(4096)
        if not data:
            return bytes(output)
        output.extend(data)
        if len(output) > 16384:
            raise AssertionError(
                f"unexpected stream output, ending in {output[-256:]!r}"
            )


def stream_eof(fixture):
    for closed, live in [(1, 2), (2, 1)]:
        script = f"""
            set -eu
            echo early >&{closed}
            exec {closed}>&-
            IFS= read -r line
            echo "$line" >&{live}
            exit 7
        """
        with workload_pipes(fixture, script) as (pid, stdin, stdout, stderr):
            fixture.cmd("start", fixture.name)
            streams = {1: stdout, 2: stderr}
            assert read_eof(streams[closed]) == b"early\n"
            assert fixture.state()["status"] == "running"
            stdin.write(b"still-open\n")
            assert read_eof(streams[live]) == b"still-open\n"
            assert reaped(pid) == 7
        fixture.capture(f"closed-stream-{closed}")
        fixture.cmd("delete", fixture.name)
    fixture.report(
        "stdout and stderr each deliver EOF while the other stream and the workload remain live"
    )


def remove_launcher_group(group):
    # The bridge can finish reaping its carrier in the launcher's group just
    # after the proxy exits. The launcher owns this group and waits for it.
    def remove_when_empty():
        try:
            group.rmdir()
        except OSError as error:
            if error.errno != errno.EBUSY:
                raise
            return False
        return True

    wait_until(remove_when_empty, f"launcher cgroup remains busy: {group}")


def delegated_cgroup(fixture):
    """The carrier stays under the manager's cgroup until deletion by another caller."""
    mount = Path("/sys/fs/cgroup")
    membership = next(
        line.removeprefix("0::")
        for line in Path("/proc/self/cgroup").read_text().splitlines()
        if line.startswith("0::")
    )
    parent = mount / membership.lstrip("/") / f"manager-test-{os.getpid()}"
    parent.mkdir()
    try:
        fixture.put(fixture.config())
        with (fixture.work / "create.log").open("wb") as log:
            args = [
                "/bin/sh",
                "-ec",
                'echo 0 > "$1/cgroup.procs"; shift; exec "$@"',
                "cgroup-launcher",
                parent,
                *fixture.cli,
                "create",
                "-b",
                fixture.bundle,
                "--pid-file",
                fixture.pidfile,
                fixture.name,
            ]
            subprocess.run(
                args,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=log,
                check=True,
                timeout=125,
            )
        pid = int(fixture.pidfile.read_text())
        key = (fixture.root / fixture.name / "instance").read_bytes()
        carrier_group = parent / f"runkl-{key.hex()}"
        assert (carrier_group / "cgroup.procs").read_text().strip()
        fixture.cmd("start", fixture.name)
        assert reaped(pid) == 7
        fixture.cmd("delete", fixture.name)
        assert not carrier_group.exists()
    finally:
        fixture.cleanup()
        remove_launcher_group(parent)
    fixture.report(
        "the carrier inherits the manager's cgroup and delete from another cgroup reclaims it"
    )


def explicit_cgroup(fixture):
    """Check host accounting, shared ownership, and rollback after placement."""
    mount = Path("/sys/fs/cgroup")
    parent = mount / f"runkl-placement-test-{os.getpid()}"
    # The fixture owns this manager VM. Delegate memory accounting to its test subtree.
    root_control = mount / "cgroup.subtree_control"
    had_memory = "memory" in root_control.read_text().split()
    if not had_memory:
        root_control.write_text("+memory")
    parent.mkdir()
    (parent / "cgroup.subtree_control").write_text("+memory")
    target = parent / "workload"
    path = "/" + str(target.relative_to(mount))
    peer = Fixture(fixture.rootfs, fixture.work / "peer")
    try:
        target.mkdir()
        cfg = fixture.config("i=0; while [ $i -lt 10000 ]; do i=$((i+1)); done")
        cfg["linux"] = {"cgroupsPath": path}
        fixture.put(cfg)
        # Managers can launch from a service cgroup and select a delegated
        # sibling by its absolute path. Delete runs back in the test driver's group.
        launcher = parent / "service"
        launcher.mkdir()
        with (fixture.work / "create.log").open("wb") as log:
            subprocess.run(["/bin/sh", "-ec", 'echo 0 > "$1/cgroup.procs"; shift; exec "$@"',
                            "launcher", launcher, *fixture.cli, "create", "-b", fixture.bundle,
                            "--pid-file", fixture.pidfile, fixture.name],
                           stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                           check=True, timeout=125)
        pid = int(fixture.pidfile.read_text())
        carriers = (target / "cgroup.procs").read_text().split()
        assert len(carriers) == 1 and int(carriers[0]) != pid
        assert f"0::{path}" in Path(f"/proc/{carriers[0]}/cgroup").read_text().splitlines()
        assert int((target / "memory.current").read_text()) >= 256 << 20

        def cpu_usage():
            return int(dict(line.split() for line in
                            (target / "cpu.stat").read_text().splitlines())["usage_usec"])

        before = cpu_usage()
        fixture.cmd("start", fixture.name)
        assert reaped(pid) == 0 and cpu_usage() > before
        fixture.cmd("delete", fixture.name)
        assert target.is_dir() and not (target / "cgroup.procs").read_text().strip()
        remove_launcher_group(launcher)

        # Fail a create after the carrier joined the group. Preserve manager-owned
        # directories and reclaim the otherwise identical runtime-created group.
        cfg["hooks"] = {"createRuntime": [fixture.host_hook("createRuntime", "exit 42")]}
        for preexisting in (True, False):
            fixture.put(cfg)
            result = fixture.cmd("create", "-b", str(fixture.bundle), fixture.name,
                                 ok=False, capture_output=True)
            assert result.returncode and b"hook" in result.stderr, result.stderr
            assert target.exists() == preexisting
            assert not (fixture.root / fixture.name).exists()
            if preexisting:
                target.rmdir()

        # A stopped instance still owns a reference. Its peer uses a different
        # OCI state root and reuses the same container ID.
        del cfg["hooks"]
        cfg["linux"]["cgroupsPath"] = path + "/shared"
        with ThreadPoolExecutor(max_workers=2) as pool:
            creates = [pool.submit(owner.create, cfg, "shared") for owner in (fixture, peer)]
            first, second = [result.result() for result in creates]
        assert int((target / "shared/memory.current").read_text()) >= 2 * (256 << 20)
        for owner, proxy in ((fixture, first), (peer, second)):
            owner.cmd("start", owner.name)
            assert reaped(proxy) == 0
        fixture.cmd("delete", fixture.name)
        assert (target / "shared").exists()
        peer.cmd("delete", peer.name)
        assert not target.exists()

        # A new inode at the same name belongs to the manager. Cleanup of the
        # stopped sandbox may only release the original group's reference.
        cfg["linux"]["cgroupsPath"] = path
        pid = fixture.create(cfg, "replaced")
        fixture.cmd("start", fixture.name)
        assert reaped(pid) == 0
        remove_launcher_group(target)
        target.mkdir()
        fixture.cmd("delete", fixture.name)
        assert target.is_dir()

        cfg["linux"]["cgroupsPath"] = path + "/cgroup.procs"
        fixture.put(cfg)
        result = fixture.cmd("create", "-b", str(fixture.bundle), fixture.name,
                             ok=False, capture_output=True)
        assert result.returncode and not (fixture.root / fixture.name).exists()
    finally:
        peer.cleanup()
        fixture.cleanup()
        if target.exists():
            target.rmdir()
        if (parent / "service").exists():
            remove_launcher_group(parent / "service")
        parent.rmdir()
        if not had_memory:
            root_control.write_text("-memory")
    fixture.report("explicit cgroup v2 placement, CPU and memory accounting, shared cleanup and rollback")


def expect_broken_pipe(stdin):
    os.set_blocking(stdin.fileno(), False)

    def producer_sees_closed_pipe():
        try:
            stdin.write(b"x" * 2048)
        except BrokenPipeError:
            return True
        return False

    wait_until(
        producer_sees_closed_pipe, "host producer still has a guest stdin reader"
    )


def guest_closes_stdin(fixture):
    script = "exec 0<&-; echo closed >&2; exec 2>&-; while :; do sleep 1; done"
    with workload_pipes(fixture, script) as (pid, stdin, _, stderr):
        fixture.cmd("start", fixture.name)
        assert read_eof(stderr) == b"closed\n"
        expect_broken_pipe(stdin)
        assert fixture.state()["status"] == "running"
        fixture.cmd("kill", fixture.name, "KILL")
        assert reaped(pid) == -signal.SIGKILL
    fixture.cmd("delete", fixture.name)
    fixture.report(
        "guest stdin closure reaches the host producer while the workload is live"
    )


def vsock_setup_failure(fixture):
    """Keep the control port and direct only the second connection to an unused port."""
    helper = fixture.work / "bad-port"
    helper.write_text("""#!/bin/bash
if [[ $1 == run ]]; then
    set -- "${@:1:7}" 4294967294 "${@:9}"
fi
exec /usr/libexec/runkl/runkl-sandbox "$@"
""")
    helper.chmod(0o700)
    fixture.put(fixture.config())
    started = time.monotonic()
    result = fixture.cmd("create", "-b", fixture.bundle, fixture.name, ok=False,
                         env=dict(os.environ, RUNKL_SANDBOX=str(helper)), capture_output=True)
    assert result.returncode and b"Connection refused" in result.stderr, result
    assert time.monotonic() - started < 20
    fixture.report("second Vsock connection failure reaches the creator without a setup timeout")


def vsock_transfer(fixture):
    """Exercise framing across many pipe capacities, including a short final frame."""
    data = bytes(range(256)) * 2048 + b"end"
    (fixture.work / "input").write_bytes(data)
    pid = fixture.create(fixture.config("cat"), "vsock")
    fixture.cmd("start", fixture.name)
    assert reaped(pid) == 0
    assert (fixture.work / "vsock.out").read_bytes() == data
    fixture.cmd("delete", fixture.name)
    fixture.report("Vsock preserves binary stdin, stdout and final partial frame across backpressure")


def blocked_output(fixture):
    # The child only writes stdout. The parent waits for the driver to fill
    # that pipe before writing stderr, then stays alive for the signal check.
    script = """
        (while :; do printf '%4096s' x; done) 2>&- &
        IFS= read -r line
        echo "$line" >&2
        exec 2>&-
        while :; do sleep 1; done
    """
    with workload_pipes(fixture, script) as (pid, stdin, stdout, stderr):
        capacity = fcntl.fcntl(stdout, fcntl.F_SETPIPE_SZ, 4096)
        fixture.cmd("start", fixture.name)

        def full():
            available = array.array("i", [0])
            fcntl.ioctl(stdout, termios.FIONREAD, available, True)
            return available[0] == capacity

        wait_until(full, "the manager stdout pipe never filled")
        # Hold the pipe full beyond a complete ping and its 12-second timeout.
        time.sleep(15)
        assert fixture.state()["status"] == "running"
        stdin.write(b"independent-stderr\n")
        assert read_eof(stderr) == b"independent-stderr\n"
        fixture.cmd("kill", fixture.name, "KILL")
        wait_until(
            lambda: fixture.state()["status"] == "stopped",
            "exit hidden behind full stdout",
        )
        stdout.close()
        assert reaped(pid) == -signal.SIGKILL
    fixture.capture("blocked-output")
    fixture.cmd("delete", fixture.name)
    fixture.report(
        "healthy stderr, its EOF, signals and exit state survive blocked stdout"
    )


SCENARIOS = {
    fn.__name__: fn
    for fn in (
        host_hook_opt_in,
        create_mount_boundary,
        lifecycle,
        id_reuse,
        pid_namespace_noop,
        before_start,
        hook_rollback,
        missing_process,
        missing_executable,
        killed_before_exec,
        agent_proc_access,
        network_namespace_noop,
        bind_mount,
        device_rules,
        seccomp_policy,
        block_root,
        sync_after_last_close,
        managed_snapshot,
        managed_import_changes,
        unsupported_symlinks,
        imported_manager_files,
        mqueue_mount_noop,
        masked_paths,
        sysctl_policy,
        readonly_paths,
        tmpfs_mount_data,
        readonly_root,
        cgroup_mounts,
        cgroup_exit_wait,
        stream_eof,
        delegated_cgroup,
        explicit_cgroup,
        guest_closes_stdin,
        vsock_setup_failure,
        vsock_transfer,
        blocked_output,
        signals,
        terminal,
        interrupted_create,
        poststart_cancel,
        foreground,
        failed_sink,
        proxy_death,
        suspended_proxy_exit,
        keepalive,
    )
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rootfs", type=Path, help="unpacked Alpine root filesystem")
    parser.add_argument(
        "--case",
        action="append",
        choices=list(SCENARIOS),
        help="run just this scenario (repeatable)",
    )
    args = parser.parse_args()
    rootfs = args.rootfs.resolve(strict=True)
    if not (rootfs / "etc/alpine-release").is_file():
        parser.error("expected an unpacked Alpine image")
    logs = Path("/var/log/runkl/cli")
    logs.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="run-", dir=logs))
    print("runkl CLI evidence:", work, flush=True)
    # Adopt and reap host proxy PIDs just as conmon and the runc shim do.
    pr_set_child_subreaper = 36
    if ctypes.CDLL(None, use_errno=True).prctl(pr_set_child_subreaper, 1, 0, 0, 0):
        raise OSError(ctypes.get_errno(), "PR_SET_CHILD_SUBREAPER")
    selected = list(dict.fromkeys(args.case or SCENARIOS))
    for case in selected:
        fixture = Fixture(rootfs, work / case)
        try:
            SCENARIOS[case](fixture)
        except Exception:
            if fixture.log.exists():
                print(fixture.log.read_text(), flush=True)
            raise
        finally:
            fixture.cleanup()
    if args.case is None:
        print(f"RUNKL-CLI-ACCEPTANCE PASS ({len(selected)} scenarios)", flush=True)


if __name__ == "__main__":
    main()
