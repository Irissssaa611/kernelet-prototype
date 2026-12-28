#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Exercise the developer Make interface offline in an isolated KVM workspace."""
import sys
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[2]


def make(env, *args, stdin="", expected=0):
    print("$ make", *args, flush=True)
    result = subprocess.run(["make", "-s", "--no-print-directory", *args], cwd=ROOT, env=env,
                            input=stdin, text=True, capture_output=True, timeout=600)
    if result.returncode != expected:
        raise AssertionError(f"{result.stdout}{result.stderr}\nMake returned {result.returncode}")
    return result


def manager_output(env, *args):
    vm = json.loads((Path(env["RUNKL_WORK_DIR"]) / "manager.json").read_text())
    return subprocess.check_output([ROOT / "runkl/tools/ssh", "-T", "-p", str(vm["port"]),
                                    "root@127.0.0.1", shlex.join(args)], text=True)


def guide_and_demos(env):
    guide = (ROOT / "book/src/runkl/developer-guide.md").read_text()
    examples = [shlex.split(line) for block in re.findall(r"^```(?:bash|sh)\n(.*?)^```$", guide, re.M | re.S)
                for line in block.splitlines() if line.startswith("make ")]
    hello = "hello | v1 | cwd=/app | argc=1 | arg=from image\n"
    shell_input = "cat /etc/alpine-release\nexit\n"
    visited = []
    for _, target, *args in examples:
        from_image = any(arg.startswith("IMAGE=") for arg in args)
        result = make(env, target, *args, stdin=shell_input if from_image else "")
        visited.append(target)
        if target in ("start-runkl", "run-runkl"):
            assert result.stdout == ("3.22.8\n" if from_image else hello), result
            assert "guest_exit=0" in result.stderr, result
            if not from_image:
                # Each guide example begins with a single selectable workload.
                make(env, "rm-runkl")
        elif target == "inspect-runkl":
            assert '"guest_exit": 0' in result.stdout and "3.22.8" in result.stdout, result
    assert set(visited) == {"create-manager", "create-runkl", "start-runkl", "run-runkl",
                            "inspect-runkl", "rm-runkl", "stop-manager"}

    # Quick start above already built and ran hello from its real Dockerfile.
    cases = {"shell": (shell_input, "3.22.8\n", "", 0),
             "multi-stage": ("", "release\n", "", 0),
             "exit-status": ("", "", "exiting with status 7", 7)}
    directory = ROOT / "runkl/tests/dockerfiles"
    assert {p.parent.name for p in directory.glob("*/Dockerfile")} == {"hello", *cases}
    make(env, "create-manager", "MANAGER_DAEMON=1")
    assert manager_output(env, "docker", "info", "--format", "{{.Driver}}").strip() == "overlay2"
    assert manager_output(env, "podman", "info", "--format", "{{.Store.GraphDriverName}}").strip() == "overlay"
    work = Path(env["RUNKL_WORK_DIR"])
    vm = (work / "manager.json").read_bytes()
    artifacts = [ROOT / ".build/asterinas.image", work / "kernel/bzImage", work / "kernel/endovisor.ko",
                 work / "input-digests.json", *sorted(p for p in (work / "install").rglob("*") if p.is_file())]
    before = [(p.stat().st_ino, p.stat().st_mtime_ns, p.stat().st_ctime_ns) for p in artifacts]
    make(env, "create-manager")
    assert (work / "manager.json").read_bytes() == vm
    for path, expected in zip(artifacts, before):
        info = path.stat()
        assert (info.st_ino, info.st_mtime_ns, info.st_ctime_ns) == expected, path
    make(env, "create-runkl", "IMAGE=alpine:3.22.8")
    make(env, "rm-runkl", "NAME=alpine")
    for name, (stdin, stdout, stderr, exit_code) in cases.items():
        result = make(env, "run-runkl", f"DOCKERFILE=./runkl/tests/dockerfiles/{name}/Dockerfile",
                      stdin=stdin, expected=2 if exit_code else 0)
        assert result.stdout == stdout and stderr in result.stderr, result
        assert f"guest_exit={exit_code}" in result.stderr, result
        make(env, "rm-runkl", f"NAME={name}")
    make(env, "stop-manager")
    print("PASS offline developer guide and all four Dockerfile demos", flush=True)


def database_examples(env):
    redis = make(env, "run-runkl", "DOCKERFILE=./examples/redis/Dockerfile",
                 stdin="set -e\nredis-start\n"
                       "redis-cli -s /tmp/redis.sock ZADD race 12 Pip 18 Waddle\n"
                       "redis-cli -s /tmp/redis.sock ZINCRBY race 10 Pip\n"
                       "redis-cli -s /tmp/redis.sock --raw ZREVRANGE race 0 0 WITHSCORES\n")
    assert redis.stdout.splitlines()[-2:] == ["Pip", "22"], redis
    make(env, "rm-runkl", "NAME=redis")
    sqlite = make(env, "run-runkl", "DOCKERFILE=./examples/sqlite/Dockerfile",
                  stdin="set -e\nsqlite3 cafe.db \"INSERT INTO menu VALUES ('Mocha', 375);\"\n"
                        "sqlite3 cafe.db 'SELECT drink FROM menu WHERE price_cents < 400 ORDER BY price_cents;'\n")
    assert sqlite.stdout.splitlines() == ["Espresso", "Mocha"], sqlite
    make(env, "rm-runkl", "NAME=sqlite")
    print("PASS offline Redis and SQLite examples", flush=True)


def storage_sharing(env):
    work = Path(env["RUNKL_WORK_DIR"])
    source = work / "storage-sharing"
    source.mkdir()
    (source / "payload").write_bytes(b"x" * (16 * 1024**2))
    file = source / "Dockerfile"
    file.write_text("FROM alpine:3.22.8\nCOPY payload /payload\nCMD " +
                    json.dumps(["sh", "-ec", 'test "$(head -c1 /payload)" = x; echo shared-root-ok']) + "\n")
    for backend, storage in (("docker", "/var/lib/docker"), ("podman", "/var/lib/containers/storage")):
        sizes = []
        for verbosity in ((), ("VERBOSE=0",), ("VERBOSE=1",)):
            result = make(env, "run-runkl", f"DOCKERFILE={file}", f"MANAGER={backend}", *verbosity)
            assert result.stdout == "shared-root-ok\n", result
            if verbosity == ("VERBOSE=1",):
                assert "[runkl] Starting workload" in result.stderr
                assert "[runkl] Collecting workload exit status" in result.stderr
            else:
                assert "[runkl]" not in result.stderr, result
            # Account for the private writable disk separately from the manager's shared image layers.
            sizes.append(int(manager_output(env, "du", "-sx", "--block-size=1",
                                            "--exclude=runkl-root.ext2", storage).split()[0]))
        # Retain all three containers: their unchanged rootfs must share layers.
        assert sizes[-1] - sizes[0] < 8 * 1024**2, (backend, sizes)
    for path in (work / "runs").glob("*/record.json"):
        record = json.loads(path.read_text())
        if record.get("source") == str(file):
            make(env, "rm-runkl", "RUN_ID=" + record["id"])
    print("PASS Docker and Podman share unchanged image layers across runs", flush=True)


def restart(env):
    """Restart on the same manager and after its VM has been discarded."""
    for backend in ("docker", "podman", "containerd"):
        name = "restart-" + backend
        make(env, "run-runkl", "IMAGE=alpine:3.22.8", f"NAME={name}", f"MANAGER={backend}",
             "MANAGER_DAEMON=1", stdin="echo first > /tmp/marker\n")
        selector = f"NAME={name}"
        info = json.loads(make(env, "inspect-runkl", selector).stdout)
        disk = Path(env["RUNKL_WORK_DIR"]) / "runs" / info["id"] / "root.ext2"
        assert disk.is_file() and info["snapshot_generation"] == info["attempt"]
        hot = make(env, "start-runkl", selector, stdin="cat /tmp/marker; echo second > /tmp/marker\n")
        assert hot.stdout == "first\n", hot
        # The proxy also uses 255 for transport failures. Only a real guest
        # EXIT can turn this run into a new restartable generation.
        normal = make(env, "start-runkl", selector, stdin="exit 255\n", expected=2)
        assert "guest_exit=255" in normal.stderr, normal
        make(env, "stop-manager")
        cold = make(env, "start-runkl", selector, stdin="cat /tmp/marker\n")
        assert cold.stdout == "second\n", cold
        latest = json.JSONDecoder().raw_decode(make(env, "inspect-runkl", selector).stdout)[0]
        assert latest["snapshot_generation"] == latest["attempt"] != info["attempt"]
        make(env, "rm-runkl", selector)
        assert not disk.exists()
        print(f"PASS {backend} writable layer across task and manager replacement", flush=True)


def walkthrough(work):
    env = dict(os.environ, RUNKL_WORK_DIR=str(work), RUNKL_IMAGE_CACHE_DIR=str(work / "images"))
    for variable in ("IMAGE", "DOCKERFILE", "NAME", "RUN_ID", "MANAGER", "MANAGER_DAEMON", "VERBOSE", "MAKEFLAGS"):
        env.pop(variable, None)
    for args in (["run-runkl"], ["create-runkl", "NAME=demo"], ["start-runkl"],
                 ["create-runkl", "IMAGE=alpine:3.22", "DOCKERFILE=foo"],
                 ["run-runkl", "IMAGE=alpine:3.22", "DOCKERFILE=foo"]):
        make(env, *args, expected=2)
    assert not (work / "manager.json").exists()
    restart(env)
    guide_and_demos(env)
    database_examples(env)

    source = work / "hello"
    source.mkdir()
    sh = subprocess.check_output([ROOT / "tools/find-busybox.sh", "--interactive"], text=True).strip()
    shutil.copy2(sh, source / "sh")
    script = source / "hello.sh"
    script.write_text("echo version-one\n")
    file = source / "Dockerfile"
    file.write_text('FROM scratch\nCOPY sh /bin/sh\nCOPY hello.sh /hello.sh\nCMD ["/bin/sh", "/hello.sh"]\n')
    recipe = f"DOCKERFILE={file}"
    make(env, "create-runkl", recipe, "MANAGER_DAEMON=1")
    record = json.loads(make(env, "inspect-runkl").stdout)
    assert record["state"] == "created" and record["container_id"]
    make(env, "start-runkl", expected=2)
    script.write_text("echo version-two\n")
    assert make(env, "start-runkl", "RUN_ID=" + record["id"]).stdout == "version-one\n"
    # A standalone Dockerfile uses the documented Dockerfile-only dependency.
    os.utime(file, None)
    assert make(env, "run-runkl", recipe).stdout == "version-two\n"
    old_archive = work / "images" / "archives" / (record["image_id"][7:] + ".tar")
    assert old_archive.exists()
    assert make(env, "start-runkl", "RUN_ID=" + record["id"]).stdout == "version-one\n"
    make(env, "rm-runkl", "RUN_ID=" + record["id"])
    assert not old_archive.exists()
    for backend in ("podman", "containerd"):
        assert make(env, "run-runkl", recipe, f"MANAGER={backend}").stdout == "version-two\n"
    storage_sharing(env)
    with file.open("a") as f:
        f.write("COPY missing-file /failure\n")
    failed = make(env, "run-runkl", recipe, expected=2)
    assert "version-two" not in failed.stdout
    assert "COPY missing-file" in make(env, "inspect-runkl", "NAME=hello").stdout

    make(env, "create-runkl", "IMAGE=alpine:3.22.8", "NAME=offline")
    info = json.loads(make(env, "inspect-runkl", "NAME=offline").stdout)
    make(env, "stop-manager")
    result = make(env, "start-runkl", "NAME=offline", stdin="echo restored; exit 7\n", expected=2)
    assert "restored" in result.stdout and "guest_exit=7" in result.stderr
    assert not (work / "manager.json").exists()
    assert not list(work.glob("manager-*/manager.ext4"))
    assert "restored" in make(env, "inspect-runkl", "NAME=offline").stdout
    for _ in range(2):
        make(env, "rm-runkl", "RUN_ID=" + info["id"])
    assert (work / "images" / "archives" / (info["image_id"][7:] + ".tar")).exists()
    print("PASS runkl developer workflow", flush=True)


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print('Usage: workflow.py\nExercise the developer Make interface offline in an isolated KVM workspace.')
        sys.exit(0)
    build = ROOT / ".build"
    build.mkdir(exist_ok=True)
    work = Path(tempfile.mkdtemp(prefix="workflow-test-", dir=build))
    print(f"Test workspace: {work}", flush=True)
    try:
        walkthrough(work)
    finally:
        make(dict(os.environ, RUNKL_WORK_DIR=str(work)), "stop-manager")
    shutil.rmtree(work)
