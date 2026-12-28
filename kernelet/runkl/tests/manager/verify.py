#!/usr/bin/python3
# SPDX-License-Identifier: MPL-2.0
"""Exercise the installed runtime using each manager's real image and lifecycle APIs."""

import argparse
import contextlib
import errno
import fcntl
import json
import os
import pty
import re
import select
import shlex
import signal
import struct
import subprocess
import termios
import threading
import time
import traceback
from pathlib import Path

EXPECTED = "3.22.8"
IMAGE_ARCHIVE = "/opt/runkl/images/alpine-3.22.8.tar"
LOG = Path("/var/log/runkl")
RUNTIME = "/usr/bin/runkl"
PODMAN = ["podman", "--hooks-dir=/opt/runkl/hooks"]
CTR = ["ctr", "--namespace", "runkl-tests"]

# Each container has a private network, rootfs and process tree. These runs
# request no external networking, host device access, or resource accounting.
POD_RUN = [*PODMAN, "run",
           "--security-opt=systempaths=unconfined", "--security-opt=no-new-privileges"]
CTR_RUN = [*CTR, "run", "--runtime=io.containerd.runc.v2",
           "--runc-binary=" + RUNTIME, "--runc-root=/run/runkl-ctr"]
ALPINE_ROOT = Path("/mnt/runkl-alpine")
SHORT = "cat /etc/alpine-release && exit 7"
LONG = "trap 'echo TERM-RECEIVED; exit 7' TERM; echo READY; while :; do sleep 1; done"


def run(argv, expected=0, timeout=120):
    print("+", shlex.join(argv), flush=True)
    p = subprocess.run(argv, capture_output=True, timeout=timeout, text=True)
    print(p.stdout, end="")
    print(p.stderr, end="")
    print(f"[exit {p.returncode}]", flush=True)
    if p.returncode != expected:
        raise RuntimeError(f"{argv[0]} returned {p.returncode}, expected {expected}")
    return p.stdout


def eventually(read, seconds=30):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        value = read()
        if value:
            return value
        time.sleep(.1)
    raise TimeoutError("expected manager or guest event did not arrive")


class GuestRecords:
    """Keep an open fd to each instance log across automatic manager deletion."""

    def __init__(self):
        self.files = {}
        self.done = threading.Event()

    def sample(self):
        for root in [Path("/run/runkl"), Path("/run/runkl-ctr")]:
            for path in [*root.glob("*/sandbox.log"), *root.glob("*/*/sandbox.log")]:
                try:
                    with path.open("rb") as f:
                        st = os.fstat(f.fileno())
                        key = (st.st_dev, st.st_ino)
                        if key not in self.files:
                            self.files[key] = open(os.dup(f.fileno()), "rb")
                            spec = path.with_name("config.json").read_bytes()
                            (LOG / (path.parent.name + ".bundle-config.json")).write_bytes(spec)
                except FileNotFoundError:
                    pass

    def monitor(self):
        while not self.done.wait(.05):
            self.sample()

    def __enter__(self):
        self.thread = threading.Thread(target=self.monitor)
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.done.set()
        self.thread.join()
        self.sample()

        logs = []
        for f in self.files.values():
            f.seek(0)
            logs.append(f.read().decode(errors="replace"))
            f.close()
        self.text = "\n".join(logs)
        print(self.text, flush=True)


def runtime_id(manager, name):
    if manager == "podman":
        return run([*PODMAN, "inspect", "--format", "{{.Id}}", name]).strip()
    return name


def assert_guest(case, evidence, instance, status=7):
    """Require both lifecycle events for this manager's actual OCI ID."""
    ident = "id=" + instance
    starts = f"guest agent STARTED {ident}"
    exits = f"guest agent EXIT {ident} wait_status={status << 8}"
    lines = evidence.text.splitlines()
    first = next((i for i, line in enumerate(lines) if line.endswith(starts)), None)
    if first is None or not any(line.endswith(exits) for line in lines[first+1:]):
        raise AssertionError(f"missing guest lifecycle record for {case} ({instance})")
    (LOG / f"{case}.guest.log").write_text("\n".join(line for line in lines if line.endswith(starts) or line.endswith(exits)) + "\n")


def argv(manager, name, script):
    if manager == "podman":
        return [*POD_RUN, "--name", name, IMAGE, "/bin/sh", "-c", script]

    # ctr provides a supported --config entry point for choosing the OCI
    # profile. Its native snapshotter owns the mounted image tree.
    cfg = {"ociVersion":"1.1.0","root":{"path":str(ALPINE_ROOT)},
           "process":{"cwd":"/","env":["PATH=/usr/bin:/bin"], "user":{"uid":0,"gid":0},
                      "args":["/bin/sh","-c",script]},
           "linux":{"namespaces":[{"type":n} for n in ("uts","ipc","mount")]}}
    path = LOG / f"{name}.oci.json"
    path.write_text(json.dumps(cfg, indent=2))
    return [*CTR_RUN, "--config", str(path), name]


def remove(manager, name):
    if manager == "podman":
        run([*PODMAN, "rm", name])
    else:
        run([*CTR, "containers", "rm", name])


def send_term(manager, name):
    cmd = [*PODMAN, "kill"] if manager == "podman" else [*CTR, "tasks", "kill"]
    run([*cmd, "--signal", "TERM", name])


def docker_default_bundle():
    """Run Docker's offline default bundle and read its imported configuration files."""
    output = run(
        ["docker", "run", "--rm", "--runtime=runkl", "--network=none", IMAGE,
         "/bin/sh", "-ec", "test -s /etc/resolv.conf; test -s /etc/hostname; "
         "test -s /etc/hosts; cat /etc/alpine-release; exit 7"],
        expected=7,
    )
    if output.strip() != EXPECTED:
        raise AssertionError(f"Docker printed {output!r}")


def restart(manager):
    """Two tasks share one writable layer. Removal retires it with the container."""
    name = "restart-" + manager
    script = ('if test -f /tmp/persist; then cat /tmp/persist; else echo first; '
              'echo retained > /tmp/persist; fi')
    if manager == "docker":
        create = ["docker", "create", "--runtime=runkl", "--network=none"]
    else:
        create = [*PODMAN, "create", "--security-opt=no-new-privileges"]
    for expected in (("first", "retained"), ("first",)):
        ident = run([*create, "--name", name, IMAGE, "/bin/sh", "-ec", script]).strip()
        owner = (Path("/var/lib/docker/containers") / ident if manager == "docker" else
                 Path("/var/lib/containers/storage/overlay-containers") / ident / "userdata")
        try:
            for value in expected:
                output = run([manager, "start", "-a", name])
                assert output.strip() == value, (manager, output, value)
                assert (owner / "runkl-root.ext2").is_file(), owner
        finally:
            run([manager, "rm", "-f", name])
        assert not (owner / "runkl-root.ext2").exists(), owner
    print(f"PASS {manager}/restart and removal", flush=True)


def podman_rejections():
    # The profile affects only opted-in containers. It must never turn an
    # unrelated user bind into an independent guest copy.
    path = Path("/srv/runkl-test-data")
    path.mkdir(exist_ok=True)
    plain = [*POD_RUN, "--annotation=org.asterinas.runkl.profile=disabled"]
    for name, options, message in [
        ("stock", plain, "unsupported tmpfs mount option rprivate"),
        ("bind", [*POD_RUN, "--volume", f"{path}:/data:ro"], "unsupported filesystem backend")
    ]:
        args = [*options, "--rm", IMAGE, "/bin/true"]
        print("+", shlex.join(args), flush=True)
        result = subprocess.run(args, text=True, capture_output=True, timeout=90)
        print(result.stderr, f"[exit {result.returncode}]", flush=True)
        if result.returncode == 0 or message not in result.stderr:
            raise AssertionError(f"{name}: unexpected acceptance or rejection reason")


def short(manager):
    name = manager + "-short"
    with contextlib.ExitStack() as cleanup:
        cleanup.callback(clean_failed_job, manager, name)
        with GuestRecords() as evidence:
            out = run(argv(manager, name, SHORT), expected=7)
            if out.strip() != EXPECTED:
                raise AssertionError(f"unexpected Alpine release {out!r}")
        assert_guest(name, evidence, runtime_id(manager, name))
        remove(manager, name)
        cleanup.pop_all()


def sandboxes():
    return set(Path("/sys/fs/cgroup").glob("runkl-*"))


def clean_failed_job(manager, name, process=None):
    """Reap the manager client and free its container after a failed assertion."""
    if manager == "podman":
        commands = [[*PODMAN, "rm", "--force", name]]
    else:
        commands = [[*CTR, "tasks", "kill", "--signal", "KILL", name],
                    [*CTR, "tasks", "rm", "--force", name], [*CTR, "containers", "rm", name]]
    try:
        for command in commands:
            try:
                subprocess.run(command, timeout=15, check=False)
            except subprocess.TimeoutExpired:
                print(f"cleanup timed out: {shlex.join(command)}", flush=True)
    finally:
        if process is not None:
            if process.poll() is None:
                process.kill()
            process.wait(timeout=15)


def longer(manager):
    before = sandboxes()
    with contextlib.ExitStack() as resources, GuestRecords() as evidence, contextlib.ExitStack() as cleanup:
        jobs = []
        for role in ["peer", "term"]:
            name = f"{manager}-{role}"
            args = argv(manager, name, LONG)
            print("+", shlex.join(args), flush=True)
            out = LOG / (name + ".stdout")
            output = resources.enter_context(out.open("w"))
            process = subprocess.Popen(args, stdout=output)
            cleanup.callback(clean_failed_job, manager, name, process)
            jobs.append((name, out, process))

            def ready():
                if process.poll() is not None:
                    raise RuntimeError(f"{name} exited before readiness: {process.returncode}")
                return "READY" in out.read_text()

            eventually(ready, 100)

        if len(sandboxes() - before) != 2:
            raise AssertionError("expected two live, separately owned sandbox cgroups")
        instances = {name: runtime_id(manager, name) for name, _, _ in jobs}

        for i, (name, out, process) in enumerate(reversed(jobs)):
            send_term(manager, name)
            status = process.wait(timeout=30)
            text = out.read_text()
            if status != 7 or "TERM-RECEIVED" not in text.splitlines():
                raise AssertionError(f"{name}: expected TERM-RECEIVED and exit 7; "
                                     f"got exit {status}, stdout={text!r}")
            remove(manager, name)
            eventually(lambda: len(sandboxes() - before) == 1 - i)
            if i == 0 and jobs[0][2].poll() is not None:
                raise AssertionError("cleanup terminated the peer container")
        cleanup.pop_all()

    for name, instance in instances.items():
        assert_guest(name, evidence, instance)


def read_until(fd, text, timeout=35):
    limit = time.monotonic() + timeout
    result = b""
    while True:
        remaining = limit - time.monotonic()
        if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
            raise TimeoutError(f"expected {text!r} in {result!r}")
        try:
            part = os.read(fd, 4096)
        except OSError as err:
            if err.errno != errno.EIO:
                raise
            part = b""
        if not part:
            raise RuntimeError(f"terminal closed before {text!r}: {result!r}")
        os.write(1, part)
        result += part
        if text in result:
            return
        result = result[-max(1500, len(text)):]


def reap_terminal(pid):
    """Reap the PTY child on error, killing it if the manager hasn't exited."""
    try:
        child, _ = os.waitpid(pid, os.WNOHANG)
    except ChildProcessError:
        return
    if child == 0:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)


def terminal():
    args = [*POD_RUN, "--name", "podman-terminal", "-it", IMAGE, "/bin/sh"]
    print("+", shlex.join(args), flush=True)
    with contextlib.ExitStack() as cleanup:
        with GuestRecords() as evidence:
            pid, master = pty.fork()
            if not pid:
                try:
                    os.execvp(args[0], args)
                except OSError:
                    os._exit(127)
            cleanup.callback(reap_terminal, pid)
            cleanup.callback(clean_failed_job, "podman", "podman-terminal")
            try:
                read_until(master, b"# ")
                for rows, cols in [(38, 90), (42, 105)]:
                    fcntl.ioctl(master, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
                    os.kill(pid, signal.SIGWINCH)
                    # Poll until the guest agent applies the manager's resize.
                    cmd = f"until [ \"$(stty size)\" = '{rows} {cols}' ]; do sleep .1; done; stty size\n"
                    os.write(master, cmd.encode())
                    read_until(master, f"\r\n{rows} {cols}\r\n".encode())

                os.write(master, b"sleep 120\n")
                time.sleep(.5)
                os.write(master, b"\x03")
                read_until(master, b"# ")

                os.write(master, b"echo SHELL-ALIVE\nexit 7\n")
                read_until(master, b"\r\nSHELL-ALIVE\r\n")
                eventually(lambda: _exited(pid))
                _, status = os.waitpid(pid, 0)
                if os.waitstatus_to_exitcode(status) != 7:
                    raise AssertionError("wrong shell status")
            finally:
                os.close(master)
        assert_guest("podman-terminal", evidence, runtime_id("podman", "podman-terminal"))
        remove("podman", "podman-terminal")
        cleanup.pop_all()


def _exited(pid):
    return os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None


def cli():
    output = run(["/opt/runkl/cli.sh", str(ALPINE_ROOT)], timeout=300)
    if not any(line.startswith("RUNKL-CLI-ACCEPTANCE PASS (") and line.endswith(" scenarios)")
               for line in output.splitlines()):
        raise AssertionError("direct CLI acceptance did not complete its scenarios")


def guide_terminal(script):
    """Drive the guide's foreground shell through a real terminal and collect its exit code."""
    pid, master = pty.fork()
    if not pid:
        try:
            os.execl("/bin/sh", "sh", "-ec", script)
        except OSError:
            os._exit(127)

    try:
        read_until(master, b"/ # ")
        os.write(master, b"cat /etc/alpine-release\n")
        read_until(master, b"\n3.22.8\r")
        os.write(master, b"exit 7\n")
        eventually(lambda: _exited(pid))
        _, status = os.waitpid(pid, 0)
        if os.waitstatus_to_exitcode(status) != 7:
            raise AssertionError("guide shell did not return the guest exit code")
    finally:
        os.close(master)
        reap_terminal(pid)


def guide_snippets(heading):
    """Read a manager section's commands with the fixture's image reference."""
    guide = Path("/opt/runkl/manager-commands.md").read_text()
    image = next(line for line in guide.splitlines() if line.startswith("image="))
    section = guide.split(f"\n## {heading}\n", 1)[1].split("\n## ", 1)[0]
    return [image + "\n" + block for block in re.findall(r"```sh\n(.*?)\n```", section, re.S)]


def guide_manager_examples(heading, manager):
    """Check retained containers and cleanup using the fixture's commands."""
    load, command, shell, inspect, cleanup = guide_snippets(heading)
    run(["/bin/sh", "-ec", load])
    try:
        output = run(["/bin/sh", "-ec", command])
        if output.strip() != EXPECTED:
            raise AssertionError(f"{manager} guide example printed {output!r}")
        guide_terminal(shell)
        listing = run(["/bin/sh", "-ec", inspect])
        for suffix, code in (("demo", 0), ("shell", 7)):
            name = f"runkl-{manager}-{suffix}"
            if name not in listing:
                raise AssertionError(f"exited container {name} disappeared")
            state = json.loads(run([manager, "inspect", name]))[0]["State"]
            if state["Status"] != "exited" or state["ExitCode"] != code:
                raise AssertionError(f"unexpected retained state: {state}")
    finally:
        run(["/bin/sh", "-ec", cleanup])
    for suffix in ("demo", "shell"):
        result = subprocess.run([manager, "inspect", f"runkl-{manager}-{suffix}"], capture_output=True)
        if result.returncode == 0:
            raise AssertionError("guide cleanup left a container behind")


def guide_podman_examples():
    """Run the Podman examples with the automatically loaded configuration."""
    guide_manager_examples("Run Alpine with Podman", "podman")


def guide_examples():
    """Execute the offline import, run, inspection and cleanup steps."""
    guide_manager_examples("Docker Engine", "docker")
    guide_podman_examples()

    mount, ctr_run, ctr_shell, inspect, cleanup = guide_snippets("Run Alpine with containerd")
    run(["/bin/sh", "-ec", mount], timeout=180)
    try:
        with GuestRecords() as records:
            output = run(["/bin/sh", "-ec", ctr_run])
        assert_guest("guide-ctr", records, "runkl-demo")
        if EXPECTED not in output.splitlines() or "guest exit status: 7" not in output.splitlines():
            raise AssertionError(f"ctr guide example printed {output!r}")
        with GuestRecords() as records:
            guide_terminal(ctr_shell)
        assert_guest("guide-ctr-shell", records, "runkl-shell")
        listing = run(["/bin/sh", "-ec", inspect])
        for name in ("runkl-demo", "runkl-shell"):
            if name not in listing:
                raise AssertionError(f"missing retained container {name}")
        tasks = run(["ctr", "tasks", "list"])
        if "runkl-demo" in tasks or "runkl-shell" in tasks:
            raise AssertionError("foreground ctr run retained an exited task")
    finally:
        run(["/bin/sh", "-ec", cleanup])
    containers = run(["ctr", "containers", "list"])
    if "runkl-demo" in containers or "runkl-shell" in containers:
        raise AssertionError("guide cleanup left containerd metadata behind")


def main():
    run(["sha256sum", RUNTIME, "/usr/libexec/runkl/runkl-sandbox",
         "/usr/libexec/runkl/runkl-agent", "/usr/libexec/runkl/asterinas.image"])
    for cmd in [["podman", "--version"], ["conmon", "--version"], ["ctr", "version"],
                ["containerd-shim-runc-v2", "-v"], [RUNTIME, "--version"]]:
        run(cmd)

    failures = {}
    try:
        run(["docker", "version"])
        run(["docker", "load", "-i", IMAGE_ARCHIVE], timeout=180)
        docker_default_bundle()
        restart("docker")
        print("PASS docker/default-bundle", flush=True)
    except Exception:
        failures["docker/default-bundle"] = traceback.format_exc()
        print(failures["docker/default-bundle"], flush=True)

    for manager in ["podman", "ctr"]:
        try:
            cmd = [*CTR, "images", "import", "--snapshotter=native"] if manager == "ctr" else [*PODMAN, "load", "-i"]
            run([*cmd, IMAGE_ARCHIVE], timeout=180)
            if manager == "ctr":
                ALPINE_ROOT.mkdir(exist_ok=True)
                run([*CTR, "images", "mount", "--snapshotter=native", IMAGE, str(ALPINE_ROOT)])
        except Exception:
            failures[manager + "-import"] = traceback.format_exc()
            print(failures[manager + "-import"])
            continue

        cases = [("short", lambda: short(manager)), ("term", lambda: longer(manager))]
        cases.append(("cli", cli) if manager == "ctr" else ("terminal", terminal))
        if manager == "podman":
            cases.append(("restart", lambda: restart("podman")))
            cases.append(("rejections", podman_rejections))
        for name, check in cases:
            try:
                check()
                print(f"PASS {manager}/{name}", flush=True)
            except Exception:
                key = manager + "/" + name
                failures[key] = traceback.format_exc()
                print(failures[key], flush=True)
        if manager == "ctr":
            run([*CTR, "images", "unmount", str(ALPINE_ROOT)])

    try:
        guide_examples()
        print("PASS guide/manager-commands", flush=True)
    except Exception:
        failures["guide/manager-commands"] = traceback.format_exc()
        print(failures["guide/manager-commands"], flush=True)

    (LOG / "failures.json").write_text(json.dumps(failures, indent=2))
    if failures:
        # The outer Make harness prints the tail of this transcript on failure.
        # Keep each cause there even when later guide scenarios have produced output.
        for name, failure in failures.items():
            print(f"FAILED {name}: {failure.strip().splitlines()[-1]}", flush=True)
        raise SystemExit("FAILED " + ", ".join(failures))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", choices=("all", "guide", "guide-podman"), default="all")
    case = parser.parse_args().case
    IMAGE = Path("/opt/runkl/image").read_text().strip()
    LOG.mkdir(parents=True, exist_ok=True)
    if case == "guide":
        guide_examples()
        print("PASS guide/manager-commands", flush=True)
    elif case == "guide-podman":
        guide_podman_examples()
        print("PASS guide/podman-commands", flush=True)
    else:
        main()
