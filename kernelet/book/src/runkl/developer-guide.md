# runkl developer guide

This guide is for developers building and validating `runkl` with Docker Engine, Podman and containerd. End-user installation and deployment will have a separate workflow. The container manager and the endovisor run on Linux. Each time the manager creates a container, `runkl` starts an Asterinas kernelet there and runs the application inside it.

## Quick start

From the top-level checkout on an x86-64 host with `/dev/kvm`, pull the development image and open a shell:

```sh
docker pull "$(cat kernelet/DOCKER_IMAGE)"
docker run --name runkl-dev -it --device /dev/kvm \
  --cap-add SYS_ADMIN --security-opt apparmor=unconfined --security-opt seccomp=unconfined \
  -v "$PWD:/asterinas" -w /asterinas/kernelet \
    "$(cat kernelet/DOCKER_IMAGE)" bash
```

The development image includes the Alpine base used by all four demos. Inside the development container, run hello:

```sh
make run-runkl DOCKERFILE=./runkl/tests/dockerfiles/hello/Dockerfile
```

Expected guest output: `hello | v1 | cwd=/app | argc=1 | arg=from image`.

## Step-by-step workflow

The steps below explain how to prepare the VM, build and run the workload, and inspect or clean it up, with the options available at each step.

### 1. Prepare the manager VM (optional)

```bash
make create-manager
```

This command starts or reuses the Linux VM that hosts the container managers. Use a development image built from this revision so its manager filesystem includes the SSH server. Both `create-runkl` and `run-runkl` prepare the VM automatically.

By default, after the last workload exits, the workflow saves logs and exit results to the host, then shuts down the VM and deletes its disk. An idle outdated VM is replaced automatically and carries the daemon setting forward. If a workload is using the outdated VM, the command reports its name and run ID and exits.

- `MANAGER_DAEMON=1` keeps the VM alive between runs.

### 2. Create the container

To create the hello container from its Dockerfile, run:

```bash
make create-runkl DOCKERFILE=./runkl/tests/dockerfiles/hello/Dockerfile
```

The workflow saves verified image archives and run records under `.build/runkl-workflow/` in the host workspace. The selected manager creates the container. The command returns its name and run ID with the application ready to start.

Choose exactly one image source.

- `DOCKERFILE=path` builds the final stage for 64-bit x86 Linux using the Dockerfile’s directory as the build context. The workflow generates the local image name. On a fresh VM, Docker needs access to any base images or external build inputs it cannot restore locally.
- `IMAGE=reference` uses an existing image, such as `alpine:3.22`. The manager first checks the host archive and its local image store, which includes the bundled Alpine image. On a miss it pulls the 64-bit x86 Linux image. It saves a verified copy in the host workspace. Later uses of the same reference reuse that copy without contacting the registry, even after VM replacement.

Optional settings

- `NAME=name` sets the workload name. The default is the Dockerfile’s directory name (e.g. `hello`) or the last component of the image repository name (e.g. `alpine`).
- `MANAGER=name` selects the container manager. Use `docker` (default), `podman` or `containerd`.
- `MANAGER_DAEMON=1` keeps the workspace’s manager VM alive after workloads exit.

### 3. Start the container

Start the hello container created in step 2 in the foreground:

```sh
make start-runkl NAME=hello
```

Start uses the container and image chosen at create time. It runs the image’s `ENTRYPOINT` and `CMD` and prints the guest exit status. Supply exactly one selector, even when only one container exists.

- `NAME=name` selects the latest attempt with that workload name.
- `RUN_ID=id` selects a specific attempt.

To create and start in one command, use `run-runkl` with the same required source and optional settings listed in step 2. For example, run a published image directly:

```bash
make run-runkl IMAGE=alpine:3.22
```

### 4. Inspect and clean up

Inspect the workload’s image ID, logs and exit status. Saved results remain available after the VM exits.

```bash
make inspect-runkl
```

Remove the stopped container, its guest caches and logs, and its host run files. The host keeps the cached image. If the workload is still running, the command reports a busy error.

```bash
make rm-runkl
```

Both commands select the only remaining workload automatically. To select a workload explicitly, pass one of these options:

- `NAME=name` selects the latest attempt with that name.
- `RUN_ID=id` selects a specific attempt.

To shut down an idle manager VM, delete its disk and clear daemon mode, run:

```bash
make stop-manager
```
