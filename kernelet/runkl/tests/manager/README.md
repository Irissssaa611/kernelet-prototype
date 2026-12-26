# Manager VM fixtures

From `kernelet/`, `make runkl-test` builds the kernel and root filesystem and boots the VM to exercise the installed runtime. Run the individual scripts with `--help` for their inputs.

`build-kernel.sh` locks the build directory and invokes `build-kernel.py`. The latter keeps separate successful-build records for Linux and endovisor. It tracks the maintained configuration fragments, patches, build scripts, environment and tool identities, plus the module's sources and those of the TypedIO host library it links. Unchanged inputs and output identities skip Kbuild. Missing exported kernel/module copies are restored without rebuilding. `make test-runkl-kernel-cache` runs the invalidation and failure-recovery checks in `test-build-kernel.py`.

The unpacked Linux source tree is treated as fixed and is not scanned. After editing it directly, use `make create-manager RUNKL_REBUILD_KERNEL=1` to run Kbuild explicitly. Regular `make linux` continues to check the source tree through Kbuild.
