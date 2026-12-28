# Asterinas benchmarks

## Comparing Asterinas kernelets, standalone Asterinas and Linux

Setting `BENCHMARK` to a workload selects the workspace's `release-lto`
profile (full LTO and one codegen unit) for both the Asterinas kernelet and
standalone Asterinas. Both builds enable `+ermsb` on x86-64.
For a ThinLTO comparison, pass `RELEASE_LTO=0` to
`make -C kernelet asterinas`, or `RELEASE=1 RELEASE_LTO=0` to the
standalone `make run_kernel`.

Setting `BENCHMARK` also selects the Linux 6.16 host configuration derived
from the image at `/opt/linux_binary_cache/vmlinuz`. Both collectors build
an unpatched Linux comparator and the Kernelet host with `DEBUG_PREEMPT`
and `X86_DEBUG_FPU` disabled. The host also enables `CONFIG_KERNELET` and `CONFIG_RSEQ_SLICE_EXTENSION` and disables
`CONFIG_X86_VSYSCALL_EMULATION`. Carrier grants remain off unless the
endovisor loads with `slice_extension=1`. The rseq backport splits generic
entry and replaces the disabled rseq debug option.
The build checks for other changes after Kconfig resolves dependencies.
Run `make -C kernelet benchmark-linux-host benchmark-linux-baseline` to build both in advance.

The local comparison and CI collectors use the same QEMU CPU for the
Asterinas kernelet, standalone Asterinas and Linux.
The default is `Icelake-Server,-pcid,+x2apic,-la57,+invtsc,-pku,-smap`.
Standalone Asterinas leaves SMAP disabled. The default hides SMAP from all
three VMs so Linux and the kernelet also omit `STAC` and `CLAC` around
user memory accesses.
All three VMs hide user protection keys (PKU) because the endovisor requires
Linux to leave them disabled.
Disabling LA57 keeps Linux on four-level page tables.
The invariant TSC provides the stable counter that vOSTD requires.
The collectors pass the CPU selected by the Kernelet Makefile to both
baselines through `BENCHMARK_QEMU_CPU`.
An explicit `QEMU_CPU` override applies to all three VMs.
To expose SMAP again, set `QEMU_CPU=Icelake-Server,-pcid,+x2apic,+smap`.
Running the standalone benchmark script directly retains its original defaults.

Except for the Vsock configuration below, the three benchmark VMs use `q35,kernel-irqchip=split`, 8 GiB of RAM and the
workload's vCPU count.
For a single-vCPU workload, the outer Linux kernel and the Asterinas kernelet
share one vCPU.
The endovisor reserves no separate CPU.
The outer Linux kernel preallocates 4 GiB of the VM's RAM for the Asterinas
kernelet, the maximum supported grant.
The remaining memory is available to Linux and the endovisor.
Each Kernelet result records both the grant and the outer VM settings.

The collectors prepare a 2 GiB ext2 volume for workloads using `/ext2` and
a 1025 MiB unformatted disk for raw fio. For each workload, all systems start
from the same compressed template. The runner expands it into a private tmpfs mounted with
`noswap` before the workload starts.

| System | How the workload reaches the image | Where the image consumes memory |
| --- | --- | --- |
| Kernelet | Asterinas ext2 or raw device → [TypedIO Block](../../book/src/typedio/block.md) → regular file at `/bench/disk.img` | Outer Linux, inside the 8 GiB VM |
| Standalone Asterinas and Linux | Guest ext2 or raw device → VirtIO-blk → QEMU raw file with writeback caching | Host, outside the 8 GiB VM |
| gVisor (ext2 only) | Bind mount of host ext2 → loop device | Host, outside the sandbox |

Outer Linux stays in QEMU. Its test volume uses neither a VirtIO drive nor
the experimental TypedIO RAM disk. The standalone VMs run these workloads
without a virtual IOMMU. The four unsuffixed fio jobs cover this configuration,
so the collectors skip the duplicate `_no_iommu` jobs.

This configuration compares application performance with memory-backed
storage. Guest direct I/O can still access memory in the backing system.
Flushes provide no persistence across a host reboot. The host must support
tmpfs with `noswap`, and the runner needs permission to mount it.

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
python3 kernelet/test/benchmark/measure-asterinas-comparison.py "$results" --source "$source_tree"
python3 kernelet/test/benchmark/report-asterinas-comparison.py "$results" --tree "$source_tree"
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

## Vsock and fio

The Vsock suite compares TypedIO in Kernelet with VirtIO in standalone
Asterinas and Linux.
The host needs `/dev/vhost-vsock` and free AF_VSOCK
ports 9000 through 9010.
The controllers use guest CID 3.
Each guest has one vCPU.
The outer Linux VM has a second vCPU for the TypedIO peer.
The kernelet starts with 256 MiB and can grow to 512 MiB.
The VirtIO peers run on the physical host.
The two-core CI budget covers both ends in all three configurations.

Each direction transfers 8 GiB with each of five message sizes
from 4 KiB through 1 MiB.
The eleventh metric is the rate of 200,000
64-byte round trips.
Only guest measurements enter the score.
The controllers check the result order, sizes and byte counts
against the [shared matrix](../../endovisor/userspace/vsock-bench-matrix.h).

The fio suite runs sequential reads and writes with both buffered and
direct I/O on the ext2 volume.
Each case uses 1 MiB operations on a 1 GiB
file, with a 60-second warmup and 100 seconds of measurement.
For the two buffered cases, the Linux guest sets `vm.dirty_ratio=100` and
`vm.dirty_background_ratio=99` so the 1 GiB file fits below both dirty
page thresholds. Linux halves the background threshold if the two limits
are equal. Periodic writeback and fio's final `fsync` remain enabled.
The twelve ext2 VM runs take at least 32 minutes in total.

The four `fio/raw_*` cases use a disposable, unmounted `/dev/vda` in each VM.
The host writes a marker in the first MiB and fills the next GiB before boot
so reads cannot be served from sparse holes. The guest checks the marker
and mount state before accessing that GiB. Raw writes destroy its contents.
Standalone Asterinas runs these cases without a virtual IOMMU to match the
other two VMs.

Each raw case uses synchronous direct I/O with one job and one outstanding
request, a 5-second warmup and a 20-second measurement. Sequential reads
and writes report MB/s for 1 MiB requests. Random reads and writes report
IOPS and mean total latency in microseconds for 4 KiB requests.
The dashboard shows overall, ext2 and raw fio means. Raw fio still exercises
the guest device file and block layer. Kernelet uses the same TypedIO Block
file backend as the ext2 cases.

## Balloon benchmarks

See [Kernelet balloon benchmarks](balloon/README.md) for the HyperAlloc-derived dynamic grant suite (`hotpath-fixed`, `hotpath-dynamic`, `inflate`, `stream`, `ftq`, and `multivm`).

## CI performance trends

The [Trends page](https://tongminglaic.github.io/kernelet/benchmarks/trends/) opens
with the [LMbench geometric mean](https://tongminglaic.github.io/kernelet/benchmarks/trends/?workload=lmbench).
Each point uses the same Linux-relative score and shared metrics as the run summary.
The system comparison table shows each measurement and its score relative
to Linux in the selected run. The LMbench geometric mean combines different
units, so it has only a relative score.
Select a workload,
metric and run to inspect the output, source revision and hardware. Click a
system in the legend to toggle its curve. The comparison table retains all measured
systems, including missing measurements and their reasons.

The [run summary](https://tongminglaic.github.io/kernelet/benchmarks/)
shows every metric from one run, grouped by benchmark suite. A score above 1×
means faster than the Linux VM in that run. Throughput uses system / Linux,
and latency uses Linux / system. Geometric means are shown separately for each
suite.
Vsock and fio require positive, finite results from the three VMs.
These suites compare VM transports and block devices.
LMbench and SQLite continue to require all four systems.
Metrics are combined within each workload, then workloads receive equal weight within
their suite. There is no combined score across suites. Select a suite name in
the score table to see which metrics count toward its score; a suite with no
shared metrics shows N/A.

The `Kernelet benchmark trends` workflow runs nightly at 02:17 UTC on the
default branch and supports manual dispatch for any branch in this repository.
Select the workflow branch in Actions, or set the optional `branch` input to
benchmark a different branch using the workflow on main:

```bash
gh workflow run kernelet-benchmark-trends.yml --ref main -f branch=my-branch
```

The book deployment workflow also accepts `operation=measure` and the same
`branch` input. With no `branch` input, CI benchmarks the workflow branch.
Each run uses the code and benchmark inventory from the tested revision.
The dashboard groups LMbench workloads by whether they use files on `/ext2`.
The ext2 group includes memory mapping, page faults, signal protection
and page-cache reads. SQLite runs the same tests with the database on
`/ext2` or `/tmp`. The dashboard labels these groups `ext2` and `ramfs`
after the benchmark names. gVisor mounts `/tmp` as tmpfs.
The fio groups cover ext2 file I/O and raw block I/O.
Each mean weights its workloads equally.
The split leaves the overall score and the number of measurements unchanged.

CI measures Vsock, the four ext2 and four raw fio workloads, and all eligible LMbench and SQLite workloads, including
`lmbench/tcp_loopback_connect_lat`, which the dashboard hides.
To resume all eligible suites, remove the workload filter in
the `plan` step of `kernelet-benchmark-trends.yml`.
Local runs and historical records are unaffected.
Workloads run serially on one x86-64 KVM runner.
GitHub selects an online runner with the `self-hosted`, `linux` and `x64`
labels. The host needs Docker, KVM, jq and Python 3 with PyYAML. The run record identifies
the runner by name. Before measuring, CI boots a gVisor KVM sandbox and
runs a command inside it.

Every workload compares its systems sequentially on the same runner boot. CI freezes
the allowed CPU topology before collection and grants all runtimes the same
Docker cpuset, using one logical CPU per distinct core reported by the runner.
A one-vCPU workload gets two host cores, including its runtime helpers. An
eight-vCPU workload gets eight. A runner with too few distinct cores records an
unsupported result.
Except for the TypedIO Vsock peer, QEMU keeps the workload’s guest vCPU count.
The runsc sandbox uses
the common host cpuset with the workload's affinity set inside the sandbox.
The runner's kernel, OS and image version, CPU identification and flags, socket,
core, SMT and NUMA topology, memory, disk characteristics and hashed boot ID are
stored in the run JSON on `benchmark-data`. Identical hardware profiles across
runs can come from different runner boots. The dashboard identifies each boot.
For LMbench and SQLite workloads that use `/ext2`, runsc receives a writable
directory from the host. The runner must support loop devices and ext2
mounts. The sandbox root remains read-only.
Guest-uptime boot metrics have no comparable start event on gVisor.

The workflow appends `runs/<run_id>.json` and the dashboard to the
`benchmark-data` branch. Open **View JSON** for settings, metric definitions,
the inventory and individual samples. Raw logs are Actions artifacts for 14 days.
Publication uses the dashboard generator on main and refreshes the shared Pages
site from main. Each branch has its own summary, run selector and trends at
`https://tongminglaic.github.io/kernelet/benchmarks/<branch>/`.
Both `/benchmarks/` and `/benchmarks/main/` show only main's runs. Publishing a
branch keeps the other branches' history available.

Branch names are encoded as one URL segment: `/` becomes `~2F`, `~` becomes
`~7E`, and other URL-escaped bytes use `~HH` instead of `%HH`. For example,
`feature/foo` is published at `/benchmarks/feature~2Ffoo/`. Names that collide
with dashboard files or directories also escape their first byte, so the
branch `trends` uses `/benchmarks/~74rends/`; `/benchmarks/trends/` remains the
main trends page.

To rebuild the dashboard from the data branch using a source checkout:

```bash
git worktree add --detach /tmp/kernelet-history origin/benchmark-data
python3 kernelet/test/benchmark/trends/build.py /tmp/kernelet-history /tmp/kernelet-site
python3 -m http.server --directory /tmp/kernelet-site 8000
```
