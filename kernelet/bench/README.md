# bench: the scripts that read the measurements

The measurements arrive in the serial log as one line per measurement, the
samples already summarised, in cycles of the time-stamp counter: `SCHED-PERF`
and `MEM-PERF` lines are printed inside the kernelet by the sched and mem
kernels (median, 99th percentile and minimum, and for `MEM-PERF` the maximum
too); `NATIVE-PERF` lines are printed in user space by `run-sched.c`, for the
same measurements on native Linux (median, 99th percentile and minimum). These
scripts aggregate them over several boots and print the tables; the
Makefile's check targets run them.

| file | what it does | run by |
|---|---|---|
| `sched-model.py` | the reference model of the sched kernel's policy: replays the scenario from the kernel's own `SCHED-TASK` and `SCHED-EV` lines, and the trace from its `SCHED: sw` lines between the `SCHED-TRACE` begin and end markers, and checks every switch the kernelet made against what strict priority with round robin would have done | `make sched-policy` |
| `sched-perf.py` | the median of the per-boot medians and the worst p99 of a kernelet task switch, a wake-up on the same and on the other vCPU, a round trip between two tenant processes, and the native Linux comparisons, with a note on which comparisons are fair; it fails if any of the four kernelet measurements has no samples in a boot | `make sched-perf` |
| `mem-perf.py` | the same aggregation for the memory costs: first touch, map, protect, read after protect, copies, fork, the child's reads, munmap; and the counters printed beside them | `make mem-perf` |

`make sched-fair`, `sched-perf` and `mem-perf` are measurements, not tests:
`make bench` runs all three and prints their tables, and never fails, because
their assertions depend on the host being quiet. The book discusses the
numbers in chapter 17 (what it costs).

## Comparing Asterinas kernelets, standalone Asterinas and Linux

Run the three-system comparison from the repository root on a quiet x86-64 KVM
host in the project development container. The collection tool needs Python
3.11 or later, PyYAML, the project build dependencies, and the native benchmark
runner's `jq`, Python `yq` and TAP networking. The reporting tool also uses
Matplotlib. Use a dedicated checkout because the upstream paired runner
reformats its test disk between systems. Set `source_tree` to that checkout and
`results` to an absolute output path.

```bash
source_tree=/path/to/benchmark-checkout
results=/path/to/comparison-results
export CARGO_INSTALL_ROOT="$source_tree/.local"
export PATH="$CARGO_INSTALL_ROOT/bin:$PATH"
export MAKEFLAGS="CARGO_OSDK=$CARGO_INSTALL_ROOT/bin/cargo-osdk"
make -C "$source_tree" install_osdk
# Populate the pinned benchmark Linux kernel if the container cache is empty.
(
    cd "$source_tree"
    source test/initramfs/src/benchmark/common/prepare_host.sh
    WGET_SCRIPT="$PWD/tools/atomic_wget.sh"
    prepare_libs
)
python3 kernelet/tools/measure-asterinas-comparison.py "$results" --source "$source_tree"
python3 kernelet/tools/report-asterinas-comparison.py "$results" --tree "$source_tree"
```

The collector freezes the eligible workload list and Git revision, then runs
three passes serially. If a runner exits unsuccessfully, the collector saves
its output under `failed-attempts/` and retries it after the other workloads.
Repeating the collection command resumes from successful runs. A separate build or test can run between complete workloads by wrapping
the entire command in `flock "$results/.workload.lock" ...`.

After the first workload, `environment.json` records the host CPU topology,
KVM guest configurations and kernel/module SHA-256 hashes. Each system's
`pass-N/<system>/<suite>/<job>/result.json` records the actual guest memory and
vCPU count. The adjacent `serial.log` contains the workload output. The
`pass-N/baselines` tree retains the upstream paired logs and result files.
After all passes, open `summary.md` for the medians, ratios, speedup figures
and links to individual samples. To inspect a collection in progress, pass
`--partial` to the reporting tool. Its `partial-summary.md` lists completed
and pending samples and displays a median once all three samples are available.
