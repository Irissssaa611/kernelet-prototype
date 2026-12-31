# Development tools

From `kernelet/`, `make create-manager` starts the workspace-local Linux manager. The Python entry point delegates image preparation and VM management to sibling modules. Run `python3 runkl/tools/main.py --help` for the commands.

`main.py` implements the development Make commands, `manager.py` manages the VM and `images.py` prepares workload images. `guest.py` runs container-manager operations inside the VM, and `ssh` supplies the connection settings. `image.mk` provides the shared image build rule.

Workflow commands default to `VERBOSE=0`, showing concise results, errors and workload output. Add `VERBOSE=1` to any workflow Make command to print `[runkl]` progress messages to stderr, including manager preparation and boot, image building or cache reuse, image import, workload startup, log collection and shutdown. Build messages name the detailed log; durations describe individual steps and do not include earlier steps. Kernel, kernelet and runtime preparation, build-input verification, and VM reuse are timed separately. Workload stdout remains available for pipes and scripts. For example: `make run-runkl DOCKERFILE=./examples/deepseek-harness/Dockerfile MANAGER_DAEMON=1 VERBOSE=1`.

The runtime installation supplies Docker's `overlay2` and Podman's native `overlay` configuration, overriding the packaged rootfs defaults when creating a manager disk. These files participate in the manager input identity, so changing them replaces an idle manager. Both drivers share unchanged image layers across containers. The manager kernel enables `CONFIG_OVERLAY_FS`.

Manager preparation delegates Rust dependency checks to Cargo. Linux and endovisor have separate successful-build records: unchanged maintained inputs and output identities skip Kbuild; endovisor-only source changes build only the module. The Linux check tracks configuration fragments, patches, build scripts, environment and tool identities, treating the unpacked Linux sources as fixed. After editing that tree directly, pass `RUNKL_REBUILD_KERNEL=1` to recheck it through Kbuild. Make links the kernelet image and installs runtime files only when their inputs change; unchanged kernel copies retain their timestamps. Switching build profiles or input paths also invalidates the corresponding link or installation. Trusted manager input checksums are retained in `input-digests.json` in the work directory and reused when the device, inode, size, mtime and ctime match. Workload archive checksums are cached only within one command, so resolving and loading an unchanged archive reads it once and the next command verifies it again.

Each example declares its local build inputs in a Makefile and includes `image.mk`. From an example directory, `make image` builds its workload image. The normal `create-runkl` and `run-runkl` commands use the same dependency rule. Make compares input modification times with a stamp written after successful archive publication. A standalone Dockerfile uses the Dockerfile itself as its dependency. Touch that file to rebuild after changing its other context files.

The host stores verified archives under `$RUNKL_WORK_DIR/images/archives`.
Set `RUNKL_IMAGE_CACHE_DIR` to relocate the cache.
Each cache belongs to one work directory.
Replacing the manager retains the archives, and removing the backing directory deletes them.
Created, running and exited workloads retain their image archive until removal.
Before launch, the workflow registers a unique attempt in `runkl-attempt.json` beside the writable disk.
The launcher and recovery helper serialize on `runkl-launch.lock` so recovery can cancel a launch that has not begun.
Only the proxy can publish the matching guest `EXIT` after writeback.
The workflow then saves the detached disk under the run ID so a replacement VM can restore it.
If saving fails and the VM exits, retrying with unchanged inputs reopens the original manager disk before saving again.
The manager’s image layers remain shared.
Each private ext2 image adds a separate storage cost.

Creation and image preparation errors report the failed operation, the available diagnostic and the log path. A full manager disk names an exited workload still resident in that VM and prints a complete `make rm-runkl RUN_ID=...` command for it. If none is recorded, the error asks the developer to check disk usage. The failed attempt is identified by its log path. The workflow retains the original command and its output in the log for debugging.

The manager reads archives through a read-only virtio-fs export and writes candidate exports through a separate staging share. Install `virtiofsd` alongside QEMU on the host. Run the development container with `--privileged` for KVM access, the read-only bind mount and daemon isolation. Missing virtio-fs support is reported during manager preparation.
