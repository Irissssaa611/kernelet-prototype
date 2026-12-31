# Linux 6.16 patches

[series](series) specifies the order in which `make patch` applies two kinds of changes.

- [upstream/](upstream/README.md) lists unmodified Linux commits by full ID, with any path filters and context options.
- [kernelet/](kernelet/README.md) contains all locally maintained patches, including Linux 6.16 adaptations and carrier hooks.

The build reads upstream changes from the [offline repository](../README.md#offline-access-to-upstream-commits).
Set `LINUX_HISTORY` to use another checkout or bare repository containing those objects.
The build resolves all inputs before applying changes. Missing commits or parents leave the source tree untouched.

The stamp covers the ordered series, including commit IDs and options, and the contents of local patches.
A changed series needs a fresh source tree. Use a new `LINUX_DIR` to preserve local work.
