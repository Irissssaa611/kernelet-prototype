# SPDX-License-Identifier: MPL-2.0
"""Resolve a workload's image and retain a verified copy outside the VM."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile

from manager import HERE, ROOT, WORK, digest, remote, write_json

CACHE = WORK / "images"


def tag(image_id):
    return "docker.io/library/runkl-cache:" + image_id.removeprefix("sha256:")


def archive(image_id):
    return CACHE / (image_id.removeprefix("sha256:") + ".tar")


def valid(image_id, index):
    path = archive(image_id)
    return path.is_file() and index["archives"].get(image_id) == digest(path)


def cached_dependencies(file):
    # Only the shipped dependency recipe and its exact source files may use the
    # prebuilt stage. Changes to the final image, scripts and guide stay local.
    cache = Path("/opt/kernelet/runkl/examples") / file.parent.name
    source = cache / "source"
    if file != ROOT / "examples" / file.parent.name / "Dockerfile" or not (source / "Dockerfile").is_file():
        return []
    if not (cache / "dependencies").is_dir():
        return []
    marker = b"\nFROM ${DEPENDENCIES} AS inputs\n"
    recipe, found, _ = file.read_bytes().partition(marker)
    if not found or (source / "Dockerfile").read_bytes().partition(marker)[0] != recipe:
        return []
    for item in source.iterdir():
        if item.name != "Dockerfile":
            local = file.parent / item.name
            if not local.is_file() or local.read_bytes() != item.read_bytes():
                return []
    if any((file.parent / name).exists() for name in (".dockerignore", "Dockerfile.dockerignore")):
        return []
    return ["--build-arg", "DEPENDENCIES=offline-dependencies",
            "--build-context", f"offline-dependencies={cache / 'dependencies'}"]


def build(vm, file, cache_from, log):
    # Let the Docker client select and stream the context, including its native
    # .dockerignore rules. Only the daemon inside the manager executes the build.
    with tempfile.TemporaryDirectory(prefix="runkl-build-") as tmp:
        iid = Path(tmp) / "image-id"
        env = {k: v for k, v in os.environ.items() if not k.startswith("DOCKER_")}
        env["PATH"] = str(HERE) + os.pathsep + env["PATH"]
        endpoint = f"ssh://root@127.0.0.1:{vm['port']}"
        contexts = cached_dependencies(file)
        builder = ["buildx", "build", "--load", *contexts] if contexts else ["build"]
        subprocess.run([WORK / "docker", "--config", tmp, "--host", endpoint, *builder,
                        "--network=host", "--platform=linux/amd64", *cache_from,
                        "--iidfile", iid, "-f", file, file.parent], env=env, check=True,
                       stdin=subprocess.DEVNULL, stdout=log, stderr=log)
        return iid.read_text().strip()


def container_image(vm, reference):
    result = remote(vm, ["docker", "image", "inspect", "--format", "{{.Os}}/{{.Architecture}} {{.Id}}", "--", reference],
                    stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    if result.returncode == 0 and result.stdout.startswith("linux/amd64 "):
        return result.stdout.split()[1]
    return None


def save(vm, image_id, index, log):
    path = archive(image_id)
    with tempfile.NamedTemporaryFile(dir=CACHE, delete=False) as tmp:
        tmp_path = Path(tmp.name)
    try:
        with tmp_path.open("wb") as output:
            remote(vm, ["docker", "image", "save", tag(image_id)], stdout=output, stderr=log, check=True)
        with tarfile.open(tmp_path) as tar:
            entry, = json.load(tar.extractfile("manifest.json"))
            config = tar.extractfile(entry["Config"]).read()
            if "sha256:" + hashlib.sha256(config).hexdigest() != image_id:
                raise RuntimeError("Image archive does not match Docker's image ID")
            layers = json.loads(config)["rootfs"]["diff_ids"]
            if len(entry["Layers"]) != len(layers):
                raise RuntimeError("Incomplete image archive")
            for name, expected in zip(entry["Layers"], layers):
                reader = tar.extractfile(name)
                checksum = hashlib.sha256()
                for block in iter(lambda: reader.read(1024 * 1024), b""):
                    checksum.update(block)
                if expected != "sha256:" + checksum.hexdigest():
                    raise RuntimeError("Image archive layer checksum mismatch")
        index["archives"][image_id] = digest(tmp_path)
        os.replace(tmp_path, path)
    finally:
        tmp_path.unlink(missing_ok=True)


def resolve(vm, file, reference, index, log):
    CACHE.mkdir(exist_ok=True)
    source = "file:" + str(file) if file else "image:" + reference
    prior = index["sources"].get(source)
    if file:
        cache_from = []
        if prior and valid(prior, index):
            load(vm, prior, "docker", index, log)
            cache_from = ["--cache-from", tag(prior)]
        image_id = build(vm, file, cache_from, log)
    elif prior and valid(prior, index):
        return prior
    else:
        image_id = container_image(vm, reference)
        if image_id is None and prior:
            image_id = container_image(vm, prior)
        if image_id is None:
            remote(vm, ["docker", "pull", "--platform=linux/amd64", "--", reference],
                   stdout=log, stderr=log, check=True)
            image_id = container_image(vm, reference)
    if not image_id or not re.fullmatch(r"sha256:[0-9a-f]{64}", image_id):
        raise RuntimeError("Expected a linux/amd64 image ID")
    remote(vm, ["docker", "tag", image_id, tag(image_id)], check=True)
    if not valid(image_id, index):
        save(vm, image_id, index, log)
    index["sources"][source] = image_id
    write_json(CACHE / "index.json", index)
    return image_id


def load(vm, image_id, manager, index, log):
    ref = tag(image_id)
    if not valid(image_id, index):
        raise RuntimeError(f"Missing or corrupt host archive for {image_id}")
    def import_archive(cmd):
        with archive(image_id).open("rb") as inp:
            remote(vm, cmd, check=True, stdin=inp, stdout=log, stderr=log)
    if manager in ("docker", "containerd") and container_image(vm, ref) != image_id:
        import_archive(["docker", "load"])
        if container_image(vm, ref) != image_id:
            raise RuntimeError("Imported Docker image ID mismatch")
    if manager == "podman":
        cmd = ["podman", "image", "inspect", "--format", "{{.Id}}", image_id[7:]]
        check = remote(vm, cmd, stdout=subprocess.PIPE, stderr=log, text=True)
        if check.returncode or check.stdout.strip().removeprefix("sha256:") != image_id[7:]:
            import_archive(["podman", "load"])
            actual = remote(vm, cmd, stdout=subprocess.PIPE, check=True, text=True).stdout.strip()
            if actual.removeprefix("sha256:") != image_id[7:]:
                raise RuntimeError("Imported Podman image ID mismatch")
    elif manager == "containerd":
        def config_id():
            listing = remote(vm, ["ctr", "images", "ls", f"name=={ref}"], check=True, stdout=subprocess.PIPE, text=True)
            for line in listing.stdout.splitlines():
                fields = line.split()
                if fields and fields[0] == ref:
                    result = remote(vm, ["ctr", "content", "get", fields[2]], stdout=subprocess.PIPE, check=True)
                    return json.loads(result.stdout)["config"]["digest"]
            return None

        if config_id() != image_id:
            import_archive(["ctr", "images", "import", "--snapshotter=native", "-"])
            if config_id() != image_id:
                raise RuntimeError("Imported containerd image ID mismatch")


def drop_copies(vm, image_id, sources, log):
    ref = tag(image_id)
    docker_refs = [ref]
    if image_id != vm.get("demo_base"):
        docker_refs.extend(key[6:] for key, value in sources.items()
                           if value == image_id and key.startswith("image:"))
    for name in docker_refs:
        if container_image(vm, name) == image_id:
            remote(vm, ["docker", "image", "rm", name], check=True, stdout=log, stderr=log)
    status = remote(vm, ["podman", "image", "exists", image_id[7:]], check=False)
    if status.returncode == 0:
        remote(vm, ["podman", "rmi", image_id[7:]], check=True, stdout=log, stderr=log)
    elif status.returncode != 1:
        raise RuntimeError("Could not check Podman image store")
    names = remote(vm, ["ctr", "images", "ls", "-q"], stdout=subprocess.PIPE, check=True, text=True)
    if ref in names.stdout.splitlines():
        remote(vm, ["ctr", "images", "rm", ref], check=True, stdout=log, stderr=log)


def read_index():
    path = CACHE / "index.json"
    return json.loads(path.read_text()) if path.exists() else {"archives": {}, "sources": {}}


if __name__ == "__main__":
    import argparse

    argparse.ArgumentParser(description=__doc__).parse_args()
