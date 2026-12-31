# Build and boot tools

`linux-init.c` builds the outer Linux initramfs’s PID 1. It mounts the pseudo-filesystems, loads the staged modules, runs the executables in `/tests/`, unloads the modules and powers off. The [Asterinas runner](asterinas/README.md) stages its launcher there.

The image target runs `python3 tools/check-image.py IMAGE` to validate the linked guest ELF. Use `tools/find-busybox.sh --interactive` to locate a static x86-64 BusyBox for test fixtures. Run either script with `--help` for its interface. The [Docker directory](docker/README.md) owns development image builds.

Staging the memory test kernel adds `--check-access` to check the barrier instructions against the copy direction and the fill and atomic targets. The hello tests feed the offline checker and the module the same malformed image cases.

From `kernelet/`, run `make check-layout` to verify directory READMEs and script help across the tracked tree, and that `typedio/Cargo.lock` names only crate versions the root `Cargo.lock` names.
