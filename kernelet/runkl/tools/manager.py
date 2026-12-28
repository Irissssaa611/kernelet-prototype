# SPDX-License-Identifier: MPL-2.0
"""Build and control one checkout's dedicated Linux manager."""
import fcntl
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import uuid

ROOT = Path(__file__).resolve().parents[2]
WORK = Path(os.environ.get("RUNKL_WORK_DIR", ROOT / ".build/runkl-workflow")).resolve()
CACHE = Path(os.environ.get("RUNKL_IMAGE_CACHE_DIR", WORK / "images")).resolve()
PUBLISHED = CACHE / "archives"
CACHE_MOUNT = Path("/mnt/runkl-cache")
STAGE_MOUNT = Path("/mnt/runkl-stage")
VM_STATE = WORK / "manager.json"
PENDING = WORK / "booting.json"
HERE = Path(__file__).resolve().parent
# Process-local by default: image archives are verified afresh on each command.
DIGESTS = {}


def progress(message):
    if os.environ.get("VERBOSE", "0") == "1":
        print(f"[runkl] {message}", file=sys.stderr, flush=True)


def write_json(path, value):
    with tempfile.NamedTemporaryFile(dir=path.parent, mode="w", delete=False) as tmp:
        json.dump(value, tmp)
        tmp.flush()
        os.fsync(tmp.fileno())
    os.replace(tmp.name, path)
    sync_directory(path.parent)



def sync_directory(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def prepare_cache():
    CACHE.mkdir(parents=True, exist_ok=True)
    # Serialize the first claim even when two work directories race.
    with (CACHE / "owner").open("a+") as owner:
        fcntl.flock(owner, fcntl.LOCK_EX)
        owner.seek(0)
        previous = owner.read().strip()
        if previous and previous != str(WORK):
            raise RuntimeError(f"Image cache belongs to {previous}; choose another RUNKL_IMAGE_CACHE_DIR")
        if not previous:
            owner.write(str(WORK))
            owner.flush()
            os.fsync(owner.fileno())
    PUBLISHED.mkdir(exist_ok=True)
    # Old indexes keep their image IDs and checksums after this restartable move.
    for archive in CACHE.glob("*.tar"):
        destination = PUBLISHED / archive.name
        if not destination.exists():
            archive.rename(destination)
        elif digest(archive) == digest(destination):
            archive.unlink()
        else:
            raise RuntimeError(f"Conflicting image archives: {archive} and {destination}")
    index_path = CACHE / "index.json"
    if index_path.exists():
        index = json.loads(index_path.read_text())
        for archive in PUBLISHED.glob("*.tar"):
            if "sha256:" + archive.stem not in index["archives"]:
                archive.unlink()
    for pending in CACHE.glob("save-*"):
        pending.unlink()
    sync_directory(PUBLISHED)
    sync_directory(CACHE)


def virtiofs_program():
    program = shutil.which("virtiofsd")
    if program is None and os.access("/usr/libexec/virtiofsd", os.X_OK):
        program = "/usr/libexec/virtiofsd"
    if program is None:
        raise RuntimeError("Install virtiofsd in the host environment running QEMU")
    devices = subprocess.check_output(["qemu-system-x86_64", "-device", "help"], text=True)
    if "vhost-user-fs-pci" not in devices:
        raise RuntimeError("Install QEMU with vhost-user-fs-pci support to mount the image cache")
    return program


def start_shares(vm):
    directory = paths(vm)[0]
    published = directory / "cache"
    published.mkdir(exist_ok=True)
    stage = directory / "stage"
    stage.mkdir(exist_ok=True)
    # Persist paths before acquiring resources so interrupted startup can recover.
    vm["shares"] = []
    vm["share_runtime"] = tempfile.mkdtemp(prefix="runkl-fs-")
    vm["cache_mount"] = str(published)
    write_json(PENDING, vm)
    try:
        subprocess.run(["mount", "--bind", PUBLISHED, published], check=True)
        subprocess.run(["mount", "-o", "remount,bind,ro", published], check=True)
    except subprocess.CalledProcessError as exc:
        raise RuntimeError("Cannot mount the host image cache read-only; run the development "
                           "container with --privileged") from exc
    arguments = ["-object", "memory-backend-memfd,id=mem,size=8G,share=on",
                 "-numa", "node,memdev=mem"]
    for tag, source in (("runkl-cache", published), ("runkl-stage", stage)):
        runtime = directory / tag
        runtime.mkdir(mode=0o700, exist_ok=True)
        sock = Path(vm["share_runtime"]) / (tag + ".sock")
        proc = subprocess.Popen(
            [ROOT.parent / "tools/run_virtiofsd.sh", "--daemon-bin", virtiofs_program(),
             "--work-dir", runtime, "--shared-dir", source, "--socket-path", sock, "--cache-mode", "never"],
            stdin=subprocess.DEVNULL, start_new_session=True)
        vm["shares"].append({"pid": proc.pid, "socket": str(sock)})
        write_json(PENDING, vm)
        deadline = time.monotonic() + 10
        while not sock.exists() and proc.poll() is None and time.monotonic() < deadline:
            time.sleep(.05)
        if not sock.exists() or proc.poll() is not None:
            raise RuntimeError(f"virtiofsd failed to start; see {runtime / 'virtiofsd.log'}")
        arguments += ["-chardev", f"socket,id={tag},path={sock}",
                      "-device", f"vhost-user-fs-pci,chardev={tag},tag={tag}"]
    return arguments


def stop_shares(vm):
    for share in vm.get("shares", []):
        pid = share["pid"]
        cmdline = Path(f"/proc/{pid}/cmdline")
        try:
            args = cmdline.read_bytes().split(b"\0")
        except FileNotFoundError:
            args = []
        if os.fsencode(share["socket"]) in args:
            os.kill(pid, signal.SIGTERM)
            for _ in range(100):
                try:
                    running = cmdline.read_bytes()
                except FileNotFoundError:
                    break
                if not running:
                    break
                time.sleep(.05)
            else:
                raise RuntimeError(f"virtiofsd is still using {share['socket']}")
        Path(share["socket"]).unlink(missing_ok=True)
        Path(share["socket"] + ".pid").unlink(missing_ok=True)
    runtime = vm.get("share_runtime")
    if runtime and Path(runtime).exists():
        Path(runtime).rmdir()
    mount = vm.get("cache_mount")
    if mount and subprocess.run(["mountpoint", "-q", mount]).returncode == 0:
        subprocess.run(["umount", mount], check=True)
    stage = paths(vm)[0] / "stage"
    if stage.exists():
        shutil.rmtree(stage)


def mount_shares(vm):
    with (paths(vm)[0] / "mounts.log").open("ab") as log:
        result = remote(vm, ["sh", "-ec",
            "mkdir -p /mnt/runkl-cache /mnt/runkl-stage; "
            "mountpoint -q /mnt/runkl-cache || mount -t virtiofs -o ro runkl-cache /mnt/runkl-cache; "
            "mountpoint -q /mnt/runkl-stage || mount -t virtiofs runkl-stage /mnt/runkl-stage; "
            'test "$(findmnt -n -o SOURCE -T /mnt/runkl-cache)" = runkl-cache; '
            'test "$(findmnt -n -o SOURCE -T /mnt/runkl-stage)" = runkl-stage; ls /mnt/runkl-cache /mnt/runkl-stage >/dev/null'],
            stdout=log, stderr=log)
    if result.returncode:
        raise RuntimeError(f"Cannot mount virtio-fs; enable CONFIG_VIRTIO_FS in the manager kernel. "
                           f"See {paths(vm)[0] / 'mounts.log'}")


def digest(path, cache=None):
    if cache is None:
        cache = DIGESTS
    path = path.resolve()
    def signature():
        info = path.stat()
        return [info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns]
    before = signature()
    previous = cache.get(str(path))
    if previous and previous[0] == before:
        return previous[1]
    h = hashlib.sha256()
    with path.open("rb") as f:
        for block in iter(lambda: f.read(1024 * 1024), b""):
            h.update(block)
    if signature() != before:
        raise RuntimeError(f"File changed while computing its checksum: {path}")
    checksum = h.hexdigest()
    cache[str(path)] = [before, checksum]
    return checksum


def current():
    return json.loads(VM_STATE.read_text()) if VM_STATE.exists() else None


def alive(vm):
    if not vm or "pid" not in vm:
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
        progress("Stopping manager VM...")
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
    stop_shares(vm)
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
        for label, cmd in (
                ("Manager kernel", [ROOT / "runkl/tests/manager/build-kernel.sh"]),
                ("Kernelet image", ["make", "image"]),
                ("runkl runtime", ["make", "-C", "runkl", "install", "install-profile", f"DESTDIR={install}"])):
            started = time.monotonic()
            progress(f"Preparing {label.lower()}... (log: {log})")
            result = subprocess.run(cmd, cwd=ROOT, env=env, stdout=output, stderr=subprocess.STDOUT)
            if result.returncode:
                raise RuntimeError(f"Manager preparation failed. See {log}")
            progress(f"{label} ready ({time.monotonic() - started:.2f}s).")
    started = time.monotonic()
    cpu = subprocess.check_output(["make", "-s", "--no-print-directory", "print-qemu-cpu"],
                                  cwd=ROOT, env=env, text=True).strip() + ",+invtsc"
    inputs = [archive, kernel / "bzImage", kernel / "endovisor.ko", Path(__file__),
              HERE / "guest.py", ROOT.parent / "tools/run_virtiofsd.sh", *sorted(x for x in install.rglob("*") if x.is_file())]
    # These are trusted host build inputs. Keep their hashes across commands;
    # ctime and inode identity also invalidate edits with restored mtimes.
    hash_file = WORK / "input-digests.json"
    previous = json.loads(hash_file.read_text()) if hash_file.exists() else {}
    hashes = dict(previous)
    checksums = {str(path): digest(path, hashes) for path in inputs}
    hashes = {str(path.resolve()): hashes[str(path.resolve())] for path in inputs}
    if hashes != previous:
        write_json(hash_file, hashes)
    identity = hashlib.sha256((str(CACHE) + cpu + json.dumps(checksums, sort_keys=True)).encode()).hexdigest()
    progress(f"Manager build inputs verified ({time.monotonic() - started:.2f}s).")
    return identity, cpu, install


def make_disk(disk, archive, install):
    started = time.monotonic()
    progress("Creating manager VM disk...")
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
    progress(f"Manager VM disk created ({time.monotonic() - started:.2f}s).")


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
        started = time.monotonic()
        progress("Starting manager VM and waiting for Docker...")
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            vm["port"] = sock.getsockname()[1]
        share_args = start_shares(vm)
        cmd = ["qemu-system-x86_64", "-name", vm["name"], "-machine", "q35,accel=kvm",
               "-cpu", cpu, "-smp", "2", "-m", "8G", "-display", "none", "-monitor", "none",
               "-serial", f"file:{serial}", "-no-reboot", "-kernel", WORK / "kernel/bzImage",
               "-drive", f"file={disk},format=raw,if=virtio", "-append", "root=/dev/vda rw rootwait console=ttyS0",
               "-nic", f"user,model=virtio-net-pci,hostfwd=tcp:127.0.0.1:{vm['port']}-:22"]
        cmd.extend(share_args)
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
                mount_shares(vm)
                progress(f"Manager VM started ({time.monotonic() - started:.2f}s).")
                if not existing:
                    # Docker archives restore tags. Seed the demo base and the
                    # guide's short tag before publishing a fresh VM as ready.
                    started = time.monotonic()
                    progress("Loading base images into the manager VM...")
                    with (directory / "demo-images.log").open("wb") as output:
                        remote(vm, ["sh", "-ec", 'for image in /opt/runkl/images/*.tar; do docker load -i "$image"; done'],
                               check=True, stdout=output, stderr=output)
                        remote(vm, ["docker", "tag", "alpine:3.22.8", "alpine:3.22"], check=True)
                    vm["demo_base"] = remote(vm, ["docker", "image", "inspect", "--format", "{{.Id}}",
                                                   "alpine:3.22.8"], capture_output=True, text=True,
                                             check=True).stdout.strip()
                    progress(f"Base images loaded ({time.monotonic() - started:.2f}s).")
                return vm
            time.sleep(1)
        raise RuntimeError(f"Manager VM failed to become ready. See {serial}")
    except BaseException:
        if "pid" in vm:
            discard(vm, keep_disk=bool(existing))
        else:
            stop_shares(vm)
            if not existing:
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
    started = time.monotonic()
    recover_boot()
    virtiofs_program()
    prepare_cache()
    progress(f"Manager prerequisites checked ({time.monotonic() - started:.2f}s).")
    archive = Path(os.environ.get("RUNKL_MANAGER_ROOTFS",
                       "/opt/kernelet/runkl/ubuntu24.04-manager-rootfs.tar.gz"))
    identity, cpu, install = build_inputs(archive)
    started = time.monotonic()
    old = current()
    if alive(old) and old["inputs"] == identity:
        remote(old, ["sh", "-ec", "test -c /dev/endovisor && systemctl is-active --quiet docker containerd"], check=True)
        mount_shares(old)
        progress(f"Reusing running manager VM ({time.monotonic() - started:.2f}s).")
        return old
    resume = old if (old and not alive(old) and old["inputs"] == identity
                     and paths(old)[1].is_file()) else None
    # An unsaved disk pins the original VM, but must not prevent reopening it.
    # Never replace it with a blank disk, or resume underneath a live caller.
    if active and (not resume or any(r["vm"] != resume["name"] or r["state"] == "running"
                                    for r in active)):
        names = ", ".join(f"{r['name']} (run ID {r['id']})" for r in active)
        raise RuntimeError(f"Workloads using an outdated or unavailable manager VM: {names}")
    if old and not alive(old):
        stop_shares(old)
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
    progress("Manager VM ready.")
    return vm


def stop():
    recover_boot()
    vm = current()
    if vm:
        discard(vm, graceful=True)
        VM_STATE.unlink()
        progress("Manager VM stopped.")


if __name__ == "__main__":
    import argparse

    argparse.ArgumentParser(description=__doc__).parse_args()
