# SPDX-License-Identifier: MPL-2.0
"""Build and control one checkout's dedicated Linux manager."""
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import uuid

ROOT = Path(__file__).resolve().parents[2]
WORK = Path(os.environ.get("RUNKL_WORK_DIR", ROOT / ".build/runkl-workflow")).resolve()
VM_STATE = WORK / "manager.json"
PENDING = WORK / "booting.json"
HERE = Path(__file__).resolve().parent


def write_json(path, value):
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as tmp:
        json.dump(value, tmp)
        tmp.flush()
        os.fsync(tmp.fileno())
    os.replace(tmp.name, path)


def digest(path):
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1024 * 1024), b""):
            h.update(block)
    return h.hexdigest()


def current():
    return json.loads(VM_STATE.read_text()) if VM_STATE.exists() else None


def alive(vm):
    if not vm:
        return False
    try:
        args = Path(f"/proc/{vm['pid']}/cmdline").read_bytes().split(b"\0")
    except FileNotFoundError:
        return False
    return os.fsencode(vm["name"]) in args


def ssh_args(vm, tty=False):
    return [str(HERE / "ssh"), "-tt" if tty else "-T", "-p", str(vm["port"]), "root@127.0.0.1"]


def remote(vm, args, **kwargs):
    if "input" not in kwargs:
        kwargs.setdefault("stdin", subprocess.DEVNULL)
    return subprocess.run(ssh_args(vm) + [shlex.join(map(str, args))], **kwargs)


def paths(vm):
    directory = WORK / vm["name"]
    return directory, directory / "manager.ext4", directory / "serial.log"


def discard(vm, graceful=False, keep_disk=False):
    _, disk, serial = paths(vm)
    if graceful and alive(vm):
        with (disk.parent / "journal.log").open("wb") as log:
            remote(vm, ["journalctl", "-b", "--no-pager", "-u", "docker", "-u", "containerd",
                        "-u", "runkl-control"], stdout=log, check=True)
        remote(vm, ["systemctl", "--no-block", "poweroff"], check=True)
        for _ in range(300):
            if not alive(vm):
                break
            time.sleep(.1)
        if alive(vm):
            raise RuntimeError(f"Manager shutdown timed out. Retained {disk} and {serial}")
    if alive(vm):
        os.kill(vm["pid"], signal.SIGTERM)
        for _ in range(100):
            if not alive(vm):
                break
            time.sleep(.1)
        if alive(vm):
            raise RuntimeError(f"Manager VM is still using {disk}")
    if not keep_disk:
        disk.unlink(missing_ok=True)
    # The serial transcript stays in the host workspace.


def build_inputs(archive):
    if not archive.is_file():
        raise RuntimeError(f"Missing manager filesystem: {archive}")
    env = os.environ.copy()
    for key in ("IMAGE", "MAKEFLAGS", "MFLAGS", "MAKEOVERRIDES", "DESTDIR"):
        env.pop(key, None)
    kernel = WORK / "kernel"
    env["RUNKL_MANAGER_BUILD"] = str(kernel)
    install = WORK / "install"
    log = WORK / "prepare.log"
    with log.open("wb") as output:
        for cmd in ([ROOT / "runkl/tests/manager/build-kernel.sh"],
                    ["make", "image"],
                    ["make", "-C", "runkl", "install", "install-profile", f"DESTDIR={install}"]):
            result = subprocess.run(cmd, cwd=ROOT, env=env, stdout=output, stderr=subprocess.STDOUT)
            if result.returncode:
                raise RuntimeError(f"Manager preparation failed. See {log}")
    cpu = subprocess.check_output(["make", "-s", "--no-print-directory", "print-qemu-cpu"],
                                  cwd=ROOT, env=env, text=True).strip() + ",+invtsc"
    inputs = [archive, kernel / "bzImage", kernel / "endovisor.ko", Path(__file__),
              HERE / "guest.py", *sorted(x for x in install.rglob("*") if x.is_file())]
    identity = hashlib.sha256((cpu + "".join(map(digest, inputs))).encode()).hexdigest()
    return identity, cpu, install


def make_disk(disk, archive, install):
    with tempfile.TemporaryDirectory(dir=disk.parent) as tmp:
        root = Path(tmp)
        subprocess.run(["tar", "-xpf", archive, "-C", root], check=True)
        if not (root / "usr/sbin/sshd").is_file():
            raise RuntimeError("Manager image lacks sshd. Rebuild the kernelet development image.")
        # The packaged Linux/amd64 client matches the engine in this rootfs.
        shutil.copy2(root / "usr/bin/docker", WORK / "docker")
        shutil.copytree(install, root, dirs_exist_ok=True)
        shutil.copy2(WORK / "kernel/endovisor.ko", root / "opt/runkl/endovisor.ko")
        shutil.copy2(HERE / "guest.py", root / "opt/runkl/workload.py")
        (root / "etc/ssh").mkdir(exist_ok=True)
        # The disk is private to QEMU user networking with loopback-only forwarding.
        shadow = root / "etc/shadow"
        lines = shadow.read_text().splitlines()
        for i, line in enumerate(lines):
            if line.startswith("root:"):
                fields = line.split(":")
                fields[1] = ""
                lines[i] = ":".join(fields)
        shadow.write_text("\n".join(lines) + "\n")
        (root / "etc/ssh/runkl.conf").write_text(
            "UsePAM no\nPermitRootLogin yes\nPermitEmptyPasswords yes\n"
            "PasswordAuthentication yes\nPubkeyAuthentication no\nAllowUsers root\n"
            "AllowTcpForwarding no\nX11Forwarding no\n")
        unit = root / "etc/systemd/system/runkl-control.service"
        unit.write_text("[Unit]\nDescription=runkl VM control\nAfter=network.target\n"
                        "[Service]\nRuntimeDirectory=sshd\nExecStartPre=/usr/bin/ssh-keygen -A\n"
                        "ExecStart=/usr/sbin/sshd -D -e -f /etc/ssh/runkl.conf\n")
        (unit.parent / "multi-user.target.wants").mkdir(exist_ok=True)
        (unit.parent / "multi-user.target.wants" / unit.name).symlink_to("../" + unit.name)
        with disk.open("xb") as image:
            image.truncate(8 * 1024**3)
        subprocess.run(["mke2fs", "-q", "-t", "ext4", "-d", root, disk], check=True)


def boot(archive, install, cpu, identity, existing=None):
    vm = dict(existing) if existing else {"name": "manager-" + uuid.uuid4().hex, "inputs": identity}
    vm.pop("pid", None)
    directory, disk, serial = paths(vm)
    directory.mkdir(exist_ok=True)
    try:
        if existing:
            if serial.exists():
                serial.rename(directory / f"serial-{time.time_ns()}.log")
        else:
            make_disk(disk, archive, install)
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            vm["port"] = sock.getsockname()[1]
        cmd = ["qemu-system-x86_64", "-name", vm["name"], "-machine", "q35,accel=kvm",
               "-cpu", cpu, "-smp", "2", "-m", "8G", "-display", "none", "-monitor", "none",
               "-serial", f"file:{serial}", "-no-reboot", "-kernel", WORK / "kernel/bzImage",
               "-drive", f"file={disk},format=raw,if=virtio", "-append", "root=/dev/vda rw rootwait console=ttyS0",
               "-nic", f"user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{vm['port']}-:22"]
        with (directory / "qemu.log").open("wb") as log:
            process = subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                                       start_new_session=True)
        vm["pid"] = process.pid
        write_json(PENDING, vm)
        deadline = time.monotonic() + 180
        while time.monotonic() < deadline and process.poll() is None:
            status = remote(vm, ["sh", "-ec", "test -c /dev/endovisor || insmod /opt/runkl/endovisor.ko; docker info >/dev/null"],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            if status.returncode == 0:
                if not existing:
                    # Docker archives restore tags. Seed the demo base and the
                    # guide's short tag before publishing a fresh VM as ready.
                    with (directory / "demo-images.log").open("wb") as output:
                        remote(vm, ["sh", "-ec", 'for image in /opt/runkl/images/*.tar; do docker load -i "$image"; done'],
                               check=True, stdout=output, stderr=output)
                        remote(vm, ["docker", "tag", "alpine:3.22.8", "alpine:3.22"], check=True)
                    vm["demo_base"] = remote(vm, ["docker", "image", "inspect", "--format", "{{.Id}}",
                                                   "alpine:3.22.8"], capture_output=True, text=True,
                                             check=True).stdout.strip()
                return vm
            time.sleep(1)
        raise RuntimeError(f"Manager VM failed to become ready. See {serial}")
    except BaseException:
        if "pid" in vm:
            discard(vm, keep_disk=bool(existing))
        elif not existing:
            disk.unlink(missing_ok=True)
        PENDING.unlink(missing_ok=True)
        raise


def recover_boot():
    if PENDING.exists():
        candidate = json.loads(PENDING.read_text())
        old = current()
        if old != candidate:
            discard(candidate, keep_disk=bool(old and old["name"] == candidate["name"]))
        PENDING.unlink()


def prepare(active):
    recover_boot()
    archive = Path(os.environ.get("RUNKL_MANAGER_ROOTFS",
                       "/opt/kernelet/runkl/ubuntu24.04-manager-rootfs.tar.gz"))
    identity, cpu, install = build_inputs(archive)
    old = current()
    if alive(old) and old["inputs"] == identity:
        remote(old, ["sh", "-ec", "test -c /dev/endovisor && systemctl is-active --quiet docker containerd"], check=True)
        return old
    if active:
        names = ", ".join(f"{r['name']} (run ID {r['id']})" for r in active)
        raise RuntimeError(f"Workloads using an outdated or unavailable manager VM: {names}")
    resume = old if old and old["inputs"] == identity and paths(old)[1].exists() else None
    vm = boot(archive, install, cpu, identity, existing=resume)
    try:
        if old and not resume:
            discard(old, graceful=True)
        write_json(VM_STATE, vm)
    except BaseException:
        discard(vm, keep_disk=bool(resume))
        raise
    finally:
        PENDING.unlink(missing_ok=True)
    return vm


def stop():
    recover_boot()
    vm = current()
    if vm:
        discard(vm, graceful=True)
        VM_STATE.unlink()


if __name__ == "__main__":
    import argparse

    argparse.ArgumentParser(description=__doc__).parse_args()
