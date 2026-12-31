# Kernelet balloon benchmarks

This suite measures Kernelet's dynamic grant balloon using the same workload families as HyperAlloc (`inflate`, `stream`, `ftq`, and `multivm`) plus a fixed-versus-dynamic grant hot-path comparison. It omits SPEC CPU 2017 `blender` because that workload requires a separate license.

| File | Purpose |
| --- | --- |
| `sources.json` | Pinned upstream repository URLs and commit SHAs for STREAM, FTQ, and `llfree-rs` `write`. |
| `inflate_probe.c` | Guest program that allocates, touches, and releases memory, pauses for host cgroup reclaim, and times regrowth and warm-touch passes. |
| `host_bench.c` | Outer-Linux runner linked with `endovisor/userspace/sandbox.c`; creates sandboxes in dedicated cgroup v2 directories, triggers `memory.reclaim`, and records `KLET_GET_STATS` and cgroup memory usage. |
| `run-balloon-benchmarks.py` | Fetches or reuses pinned sources, builds static guest binaries and `host_bench`, packages the guest overlay initramfs, runs workloads serially with exclusive CPU pinning, and writes `results.json`, `results.csv`, and `summary.md`. |

## Workloads

| Workload | Description |
| --- | --- |
| `hotpath-fixed` | 4-thread `write` (1 GiB) with `memory_initial == memory_max == 2048 MiB`, measuring steady-state allocator overhead. |
| `hotpath-dynamic` | 4-thread `write` (1 GiB) starting from `memory_initial = 128 MiB` up to `memory_max = 2048 MiB`, measuring dynamic growth. |
| `inflate` | Guest touches and frees `shrink_mib` MiB, waits while the outer host writes to `/sys/fs/cgroup/bench-0/memory.reclaim`, then times two `mmap` + touch passes (`touch1` regrowth, `touch2` warm). |
| `stream` | 4-thread STREAM (Copy, Scale, Add, Triad so `checkSTREAMresults()` passes) without mid-run reclaim. |
| `stream-shrink` | 4-thread STREAM preceded by a warmup allocation/free and interrupted by cgroup `memory.reclaim` after `shrink_delay_ms`. |
| `ftq` | 4-thread FTQ (`-t 4 -n 96 -i 28`) without mid-run reclaim. |
| `ftq-shrink` | 4-thread FTQ preceded by a warmup allocation/free and interrupted by cgroup `memory.reclaim` after `shrink_delay_ms`. |
| `multivm-simultaneous` | Three Asterinas sandboxes launched together in separate cgroups, each running three rounds of 4-thread `write`. |
| `multivm-staggered` | Same three sandboxes launched 3 s apart, tracking per-sandbox duration and aggregate memory usage. |

## Running

Run inside the pinned Kernelet development container with `/dev/kvm` available. Pass `--pin-cpus` to bind each QEMU process exclusively to dedicated host CPUs. Existing checkouts under `kernelet/test/benchmark/hyperalloc/` are reused automatically when present; otherwise `run-balloon-benchmarks.py` clones the pinned commits into `kernelet/.build/balloon-bench/src/`.

```sh
python3 kernelet/test/benchmark/balloon/run-balloon-benchmarks.py \
  --out /path/to/results \
  --pin-cpus 0-3
```

Pass `--help` to inspect all options, including `--workloads`, `--vcpus`, `--host-mem-gib`, `--initial-mib`, `--max-mib`, `--shrink-mib`, and `--iters`.
