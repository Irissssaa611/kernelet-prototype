# Development tools

From `kernelet/`, `make create-manager` starts the workspace-local Linux manager. The Python entry point delegates image preparation and VM management to sibling modules. Run `python3 runkl/tools/main.py --help` for the commands.

`main.py` implements the development Make commands, `manager.py` manages the VM and `images.py` prepares workload images. `guest.py` runs container-manager operations inside the VM, and `ssh` supplies the connection settings. `image.mk` provides the shared image build rule.

Each example declares its local build inputs in a Makefile and includes `image.mk`. From an example directory, `make image` builds its workload image. The normal `create-runkl` and `run-runkl` commands use the same dependency rule. Make compares input modification times with a stamp written after successful archive publication. A standalone Dockerfile uses the Dockerfile itself as its dependency. Touch that file to rebuild after changing its other context files.

The host stores verified archives under `$RUNKL_WORK_DIR/images/archives`. Set `RUNKL_IMAGE_CACHE_DIR` to relocate the cache. Each cache belongs to one work directory. Replacing the manager retains the archives, and removing the backing directory deletes them. Old archives are removed once every source and created or running workload releases them.

The manager reads archives through a read-only virtio-fs export and writes candidate exports through a separate staging share. Install `virtiofsd` alongside QEMU on the host. Run the development container with `--privileged` for KVM access, the read-only bind mount and daemon isolation. Missing virtio-fs support is reported during manager preparation.
