# Upstream Linux commits

Each line pins a full [mainline Linux](https://git.kernel.org/pub/scm/linux/kernel/git/torvalds/linux.git/) commit
followed by optional `git apply` arguments and the commit subject.
The build extracts the first-parent diff from the [offline Git cache](../../README.md#offline-access-to-upstream-commits).

- `entry.series` prepares generic entry, x86 thread flags, user access and MM CID.
- `rseq.series` adds the fast path, time slice extensions and ABI v2.
- `abi-fixes.series` brings in the remaining ABI fixes through Linux 7.1.

The path filters skip unrelated changes and files handled by the [6.16 adaptations](../kernelet/README.md).
Only the five entries marked `-C0`, `-C1` or `-C2` relax context matching where Linux 6.16 differs.
All other entries require the full patch context.
