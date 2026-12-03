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

Setting `BENCHMARK` to a workload selects the workspace's `release-lto`
profile (full LTO and one codegen unit) for both the Asterinas kernelet and
standalone Asterinas. For a ThinLTO comparison, pass `RELEASE_LTO=0` to
`make -C kernelet asterinas-native`, or `RELEASE=1 RELEASE_LTO=0` to the
standalone `make run_kernel`.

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

## CI performance trends

The [Trends page](https://asterinas.github.io/kernelet-prototype/benchmarks/trends/) plots
one observation per workload and system per Actions run. Select a workload,
metric and run to inspect the output, source revision and hardware. Click a
system in the legend to toggle its curve. The comparison table retains all measured
systems, including missing measurements and their reasons.

The [run summary](https://asterinas.github.io/kernelet-prototype/benchmarks/)
shows every metric from one run, grouped by benchmark suite. A score above 1×
means faster than the Linux VM in that run. Throughput uses system / Linux,
and latency uses Linux / system. The overall and suite scores use the metrics
with positive, finite results on all four systems. Each workload contributes
one geometric mean, giving each workload equal weight. Select the coverage
count to see which metrics count toward the scores.

The `Kernelet benchmark trends` workflow runs nightly at 02:17 UTC on the
default branch and supports manual dispatch. Both use the inventory from the
tested revision. Workloads run serially on one x86-64 KVM runner.
The repository variable `KERNELET_BENCHMARK_RUNNER` can select a dedicated
runner label. The default is GitHub-hosted `ubuntu-24.04`. gVisor uses the KVM platform. Before measuring, CI starts a small KVM sandbox
and runs a command inside it.

Every workload compares its systems sequentially on the same runner boot. CI freezes
the allowed CPU topology before collection and grants all runtimes the same
Docker cpuset, using one logical CPU per distinct core reported by the runner.
A one-vCPU workload gets two host cores, including its runtime helpers. An
eight-vCPU workload gets eight. A runner with too few distinct cores records an
unsupported result. QEMU keeps the workload’s guest vCPU count, and runsc uses
the common host cpuset with the workload's affinity set inside the sandbox.
The runner's kernel, OS and image version, CPU identification and flags, socket,
core, SMT and NUMA topology, memory, disk characteristics and hashed boot ID are
stored in the run JSON on `benchmark-data`. Identical hardware profiles across
runs can come from different runner boots. The dashboard identifies each boot.
Guest-uptime boot metrics have no comparable start event on gVisor.

PVM runs the workload in a second Linux guest inside a disposable QEMU/KVM VM.
Both Linux kernels are built from the checksum-pinned, unmodified
`virt-pvm/linux` revision in `trends/pvm/build.sh`. PVM and Kernelet get the
same outer VM budget and the same workload CPU and memory budget. PVM's outer
kernel boots with `pti=off nokaslr` and the guest with `pti=off`. Each sample
requires the PVM KVM backend, the guest's paravirtual CPU feature, and a
successful workload exit. The run record identifies the source revision and
kernel/config hashes. A failed PVM probe records missing PVM results while
the other systems run. PVM raw values appear in Trends and the run tables.
The additional Kernelet/PVM score uses their common metrics, with PVM at 1×.
The historical Linux-normalized four-system average retains its original sample set.

The workflow appends `runs/<run_id>.json` and the dashboard to the
`benchmark-data` branch. Open **View JSON** for settings, metric definitions,
the inventory and individual samples. Raw logs are Actions artifacts for 14 days.
To rebuild the dashboard from the data branch using a source checkout:

```bash
git worktree add --detach /tmp/kernelet-history origin/benchmark-data
python3 kernelet/bench/trends/build.py /tmp/kernelet-history /tmp/kernelet-site
python3 -m http.server --directory /tmp/kernelet-site 8000
```
