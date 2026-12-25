# SPDX-License-Identifier: MPL-2.0

import argparse
import csv
import gzip
import json
import os
import re
import shlex
import shutil
import statistics
import subprocess
import sys
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
KERNELET = HERE.parents[2]
REPO = KERNELET.parent
HYPERALLOC_CACHE = KERNELET / "test/benchmark/hyperalloc"
WORKLOADS_DEFAULT = [
    "hotpath-fixed",
    "hotpath-dynamic",
    "inflate",
    "stream",
    "stream-shrink",
    "ftq",
    "ftq-shrink",
    "multivm-simultaneous",
    "multivm-staggered",
]


def run_cmd(cmd, cwd=None, env=None, check=True, timeout=None):
    return subprocess.run(cmd, cwd=cwd, env=env, check=check, timeout=timeout)


def ensure_sources(src_root):
    manifest = json.loads((HERE / "sources.json").read_text())
    resolved = {}
    src_root.mkdir(parents=True, exist_ok=True)
    for name, info in manifest.items():
        cached = HYPERALLOC_CACHE / name
        if cached.is_dir():
            resolved[name] = cached
            continue
        dest = src_root / name
        if not dest.is_dir():
            run_cmd(["git", "clone", info["url"], str(dest)])
        run_cmd(["git", "-C", str(dest), "checkout", "--detach", info["commit"]])
        resolved[name] = dest
    return resolved


def build_guest_bins(sources, build_dir):
    bin_dir = build_dir / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)

    inflate_bin = bin_dir / "inflate_probe"
    run_cmd([
        "gcc",
        "-O2",
        "-static",
        "-Wall",
        "-Wextra",
        str(HERE / "inflate_probe.c"),
        "-o",
        str(inflate_bin),
    ])

    stream_src = sources["hyperalloc-stream"] / "stream.c"
    stream_bin = bin_dir / "stream"
    run_cmd([
        "gcc",
        "-O2",
        "-static",
        "-fopenmp",
        "-DSTREAM_ARRAY_SIZE=45000000",
        "-DNTIMES=20",
        "-DCOPY",
        "-DSCALE",
        "-DADD",
        "-DTRIAD",
        str(stream_src),
        "-o",
        str(stream_bin),
    ])

    ftq_dir = sources["hyperalloc-ftq"] / "ftq"
    ftq_bin = bin_dir / "t_ftq"
    run_cmd([
        "gcc",
        "-O1",
        "-static",
        "-I" + str(ftq_dir.parent / "common"),
        "-DASMx8664",
        "-D_WITH_PTHREADS_",
        "-DCORE63",
        "-D_GNU_SOURCE",
        "-fexpensive-optimizations",
        "-m64",
        str(ftq_dir / "ftq.c"),
        "-o",
        str(ftq_bin),
        "-lpthread",
    ])

    llfree_dir = sources["llfree-rs"]
    cargo_target = build_dir / "llfree-target"
    env = os.environ.copy()
    env["CARGO_TARGET_DIR"] = str(cargo_target)
    env["RUSTFLAGS"] = "-C target-feature=+crt-static"
    run_cmd(
        [
            "cargo",
            "build",
            "--release",
            "--manifest-path",
            str(llfree_dir / "Cargo.toml"),
            "--package",
            "llfree-bench",
            "--bin",
            "write",
            "--target",
            "x86_64-unknown-linux-gnu",
        ],
        env=env,
    )
    write_bin = bin_dir / "write"
    shutil.copy2(
        cargo_target / "x86_64-unknown-linux-gnu/release/write",
        write_bin,
    )
    return {
        "inflate_probe": inflate_bin,
        "stream": stream_bin,
        "t_ftq": ftq_bin,
        "write": write_bin,
    }


def build_guest_initramfs(base_archive, bins, out_archive):
    staging = out_archive.parent / "guest-overlay"
    if staging.exists():
        shutil.rmtree(staging)
    staging.mkdir(parents=True)
    for name, src in bins.items():
        dst = staging / name
        shutil.copy2(src, dst)
        dst.chmod(0o755)
    overlay = out_archive.parent / "overlay.cpio"
    files = "\n".join(sorted(bins.keys())) + "\n"
    proc = subprocess.run(
        ["cpio", "-o", "-H", "newc"],
        cwd=staging,
        input=files.encode(),
        stdout=subprocess.PIPE,
        check=True,
    )
    overlay.write_bytes(proc.stdout)
    if base_archive.suffix == ".gz":
        base_bytes = gzip.decompress(base_archive.read_bytes())
    else:
        base_bytes = base_archive.read_bytes()
    trailer = b"070701"
    marker = b"TRAILER!!!\x00"
    idx = base_bytes.rfind(marker)
    if idx < 110 or base_bytes[idx - 110 : idx - 104] != trailer:
        raise RuntimeError(f"unexpected cpio trailer in {base_archive}")
    out_archive.write_bytes(base_bytes[: idx - 110] + overlay.read_bytes())


def build_host_components(linux_dir, build_dir, jobs):
    run_cmd([
        "make",
        f"LINUX_DIR={linux_dir}",
        f"JOBS={jobs}",
        "endovisor-module",
        "image",
    ], cwd=KERNELET)
    init_bin = build_dir / "init"
    run_cmd([
        "gcc",
        "-static",
        "-O2",
        "-Wall",
        "-Wextra",
        str(KERNELET / "tools/linux-init.c"),
        "-o",
        str(init_bin),
    ])
    host_bench = build_dir / "host_bench"
    run_cmd([
        "gcc",
        "-static",
        "-O2",
        "-Wall",
        "-Wextra",
        "-I" + str(KERNELET / "endovisor/uapi"),
        "-I" + str(KERNELET / "endovisor/userspace"),
        str(HERE / "host_bench.c"),
        str(KERNELET / "endovisor/userspace/sandbox.c"),
        "-pthread",
        "-o",
        str(host_bench),
    ])
    return host_bench


def make_guest_cmdline(command):
    return " ".join([
        "rdinit=/init",
        "console=ttyS0",
        "loglevel=error",
        "SHELL=/bin/sh",
        "LOGNAME=root",
        "HOME=/",
        "USER=root",
        "PATH=/bin:/benchmark",
        "KERNELET_TEST=1",
        "CONFORMANCE_TEST_SUITE=ltp",
        "CONFORMANCE_TEST_WORKDIR=/tmp",
        "CONFORMANCE_TEST_SELECTOR=",
        "CONFORMANCE_TEST_GVISOR_FILTER=",
        "CONFORMANCE_TEST_EXTRA_BLOCKLISTS=",
        "PJDFSTEST_FS_TYPE=ext2",
        "XFSTESTS_FS_TYPE=ext2",
        "XFSTESTS_RUNLIST=short.list",
        "XFSTESTS_TEST_DEV=/dev/vdd",
        "XFSTESTS_SCRATCH_DEV=/dev/vde",
        "INTEL_TDX=0",
        "--",
        f"/bin/sh -c {shlex.quote(command)}; klet_status=$?;",
        "grep '^KerneletGrantPeak:' /proc/meminfo;",
        "printf '\\nKLET-WORKLOAD-EXIT %d\\n' \"$klet_status\"",
    ])


def workload_spec(name, args):
    v = args.vcpus
    if name == "hotpath-fixed":
        return {
            "nr_sandboxes": 1,
            "initial_mib": args.max_mib,
            "max_mib": args.max_mib,
            "shrink_mib": 0,
            "shrink_delay_ms": 0,
            "stagger_ms": 0,
            "command": f"/write -t{v} -m1",
        }
    if name == "hotpath-dynamic":
        return {
            "nr_sandboxes": 1,
            "initial_mib": args.initial_mib,
            "max_mib": args.max_mib,
            "shrink_mib": 0,
            "shrink_delay_ms": 0,
            "stagger_ms": 0,
            "command": f"/write -t{v} -m1",
        }
    if name == "inflate":
        return {
            "nr_sandboxes": 1,
            "initial_mib": args.initial_mib,
            "max_mib": args.max_mib,
            "shrink_mib": args.shrink_mib,
            "shrink_delay_ms": 0,
            "stagger_ms": 0,
            "command": f"/inflate_probe {args.shrink_mib}",
        }
    if name == "stream":
        return {
            "nr_sandboxes": 1,
            "initial_mib": args.initial_mib,
            "max_mib": args.max_mib,
            "shrink_mib": 0,
            "shrink_delay_ms": 0,
            "stagger_ms": 0,
            "command": f"cd / && OMP_NUM_THREADS={v} /stream && cat Copy.csv",
        }
    if name == "stream-shrink":
        return {
            "nr_sandboxes": 1,
            "initial_mib": args.initial_mib,
            "max_mib": args.max_mib,
            "shrink_mib": args.shrink_mib,
            "shrink_delay_ms": 200,
            "stagger_ms": 0,
            "command": f"cd / && /inflate_probe {args.shrink_mib} --warmup && OMP_NUM_THREADS={v} /stream && cat Copy.csv",
        }
    if name == "ftq":
        return {
            "nr_sandboxes": 1,
            "initial_mib": args.initial_mib,
            "max_mib": args.max_mib,
            "shrink_mib": 0,
            "shrink_delay_ms": 0,
            "stagger_ms": 0,
            "command": f"cd / && /t_ftq -t {v} -n 96 -i 28 && cat counts.dat",
        }
    if name == "ftq-shrink":
        return {
            "nr_sandboxes": 1,
            "initial_mib": args.initial_mib,
            "max_mib": args.max_mib,
            "shrink_mib": args.shrink_mib,
            "shrink_delay_ms": 100,
            "stagger_ms": 0,
            "command": f"cd / && /inflate_probe {args.shrink_mib} --warmup && /t_ftq -t {v} -n 96 -i 28 && cat counts.dat",
        }
    if name == "multivm-simultaneous":
        return {
            "nr_sandboxes": 3,
            "initial_mib": args.initial_mib,
            "max_mib": args.max_mib,
            "shrink_mib": 0,
            "shrink_delay_ms": 0,
            "stagger_ms": 0,
            "command": f"/write -t{v} -m1 && /write -t{v} -m1 && /write -t{v} -m1",
        }
    if name == "multivm-staggered":
        return {
            "nr_sandboxes": 3,
            "initial_mib": args.initial_mib,
            "max_mib": args.max_mib,
            "shrink_mib": 0,
            "shrink_delay_ms": 0,
            "stagger_ms": 3000,
            "command": f"/write -t{v} -m1 && /write -t{v} -m1 && /write -t{v} -m1",
        }
    raise ValueError(f"unknown workload: {name}")


def package_host_initramfs(run_dir, build_dir, linux_dir, guest_archive, host_bench, spec, vcpus):
    stage = run_dir / "stage"
    if stage.exists():
        shutil.rmtree(stage)
    for sub in ("dev", "proc", "sys", "modules", "tests"):
        (stage / sub).mkdir(parents=True)
    shutil.copy2(build_dir / "init", stage / "init")
    shutil.copy2(KERNELET / "endovisor/endovisor.ko", stage / "modules/endovisor.ko")
    (stage / "modules/order").write_text("endovisor.ko\n")
    shutil.copy2(KERNELET / ".build/asterinas.image", stage / "asterinas.image")
    shutil.copy2(guest_archive, stage / "native.cpio")
    shutil.copy2(host_bench, stage / "tests/10-bench")
    (stage / "tests/10-bench").chmod(0o755)
    conf_header = (
        f"mode={spec['name']} nr_sandboxes={spec['nr_sandboxes']} vcpus={vcpus} "
        f"initial_mib={spec['initial_mib']} max_mib={spec['max_mib']} "
        f"shrink_mib={spec['shrink_mib']} shrink_delay_ms={spec['shrink_delay_ms']} "
        f"stagger_ms={spec['stagger_ms']} max_tasks=1024\n"
    )
    (stage / "bench.conf").write_text(conf_header + make_guest_cmdline(spec["command"]) + "\n")
    manifest = run_dir / "host.list"
    manifest.write_text("\n".join([
        "dir /dev 0755 0 0",
        "dir /proc 0755 0 0",
        "dir /sys 0755 0 0",
        "dir /modules 0755 0 0",
        "dir /tests 0755 0 0",
        "nod /dev/console 0600 0 0 c 5 1",
        f"file /init {stage / 'init'} 0755 0 0",
        f"file /modules/endovisor.ko {stage / 'modules/endovisor.ko'} 0644 0 0",
        f"file /modules/order {stage / 'modules/order'} 0644 0 0",
        f"file /asterinas.image {stage / 'asterinas.image'} 0644 0 0",
        f"file /native.cpio {stage / 'native.cpio'} 0644 0 0",
        f"file /bench.conf {stage / 'bench.conf'} 0644 0 0",
        f"file /tests/10-bench {stage / 'tests/10-bench'} 0755 0 0",
    ]) + "\n")
    gen_init_cpio = linux_dir / "usr/gen_init_cpio"
    host_cpio = run_dir / "host.cpio.gz"
    proc = subprocess.run([str(gen_init_cpio), str(manifest)], stdout=subprocess.PIPE, check=True)
    host_cpio.write_bytes(gzip.compress(proc.stdout, compresslevel=1))
    return host_cpio


def parse_run_logs(name, host_log, status_log, serial_log):
    host_text = host_log.read_text(errors="replace")
    status_text = status_log.read_text(errors="replace")
    serial_text = serial_log.read_text(errors="replace")
    combined_host = host_text + "\n" + status_text
    result = {
        "workload": name,
        "ok": False,
        "host_teardown_ok": (
            "INIT: /tests/10-bench exited 0" in combined_host
            and "INIT: unloaded endovisor" in combined_host
            and "INIT: done" in combined_host
        ),
        "live_pages_zero": bool(re.search(r"grant: \d+ pages allocated, \d+ released, 0 live", host_text)),
    }
    m_done = re.search(r"BENCH-DONE mode=\S+ rc=(\d+)(?: total_wall_ms=([0-9.]+))? peak_(?:total_)?cg_kib=(\d+)", host_text)
    if m_done:
        result["bench_rc"] = int(m_done.group(1))
        if m_done.group(2):
            result["total_wall_ms"] = float(m_done.group(2))
        result["peak_cg_kib"] = int(m_done.group(3))
    sb_matches = re.findall(
        r"BENCH-SANDBOX id=(\d+) mode=\S+ wall_ms=([0-9.]+) peak_granted_kib=(\d+) how=(\d+) code=(\d+)",
        host_text,
    )
    if sb_matches:
        result["sandbox_walls_ms"] = [float(x[1]) for x in sb_matches]
        result["sandbox_wall_ms_max"] = max(result["sandbox_walls_ms"])
        result["peak_granted_kib"] = max(int(x[2]) for x in sb_matches)
    m_rec = re.search(
        r"BENCH-RECLAIM tag=\S+ rc=(-?\d+) errno=(\d+) reclaim_ms=([0-9.]+) "
        r"requested_kib=(\d+) granted_before_kib=(\d+) granted_after_kib=(\d+) "
        r"cg_before_kib=(\d+) cg_after_kib=(\d+)",
        host_text,
    )
    if m_rec:
        result["reclaim_rc"] = int(m_rec.group(1))
        result["reclaim_errno"] = int(m_rec.group(2))
        result["reclaim_ms"] = float(m_rec.group(3))
        result["reclaim_requested_kib"] = int(m_rec.group(4))
        result["granted_before_kib"] = int(m_rec.group(5))
        result["granted_after_kib"] = int(m_rec.group(6))
        result["reclaimed_kib"] = int(m_rec.group(5)) - int(m_rec.group(6))
    m_grant = re.search(r"grant: (\d+) pages allocated, (\d+) released, (\d+) live", host_text)
    if m_grant:
        result["grant_allocated_pages"] = int(m_grant.group(1))
        result["grant_released_pages"] = int(m_grant.group(2))
        result["grant_live_pages"] = int(m_grant.group(3))
    m_inf = re.search(r"INFLATE-RESULT mib=(\d+) touch0_ms=([0-9.]+) touch1_ms=([0-9.]+) touch2_ms=([0-9.]+)", serial_text)
    if m_inf:
        result["touch0_ms"] = float(m_inf.group(2))
        result["touch1_ms"] = float(m_inf.group(3))
        result["touch2_ms"] = float(m_inf.group(4))
    writes = re.findall(r"^\d+,(\d+),(\d+),(\d+),(\d+),(\d+),(\d+),(\d+)\r?$", serial_text, re.M)
    if writes:
        result["write_aavg_ms"] = [int(w[1]) for w in writes]
        result["write_aavg_mean_ms"] = statistics.mean(result["write_aavg_ms"])
        result["write_favg_mean_ms"] = statistics.mean(int(w[4]) for w in writes)
    m_copy = re.search(r"^Copy:\s+([0-9.]+)", serial_text, re.M)
    if m_copy:
        result["stream_copy_best_mbs"] = float(m_copy.group(1))
        result["stream_validated"] = "Solution Validates" in serial_text
    if "ftq" in name:
        vals = [int(v) for v in re.findall(r"^\s*(\d{5,})\s*$", serial_text, re.M)]
        if vals:
            vals.sort()
            result["ftq_samples"] = len(vals)
            result["ftq_min"] = vals[0]
            result["ftq_median"] = statistics.median(vals)
            result["ftq_p99"] = vals[min(len(vals) - 1, int(len(vals) * 0.99))]
    m_peak = re.search(r"KerneletGrantPeak:\s+(\d+)\s+kB", serial_text)
    if m_peak:
        result["guest_grant_peak_kib"] = int(m_peak.group(1))
    expected_exits = 3 if name.startswith("multivm-") else 1
    result["guest_exits_ok"] = len(re.findall(r"KLET-WORKLOAD-EXIT 0\b", serial_text)) == expected_exits
    result["ok"] = (
        result["host_teardown_ok"]
        and result["live_pages_zero"]
        and result.get("bench_rc") == 0
        and result["guest_exits_ok"]
    )
    return result


def write_reports(out_dir, rows):
    (out_dir / "results.json").write_text(json.dumps(rows, indent=2) + "\n")
    keys = sorted({k for row in rows for k in row.keys()})
    with (out_dir / "results.csv").open("w", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=keys)
        writer.writeheader()
        for row in rows:
            writer.writerow({k: json.dumps(v) if isinstance(v, list) else v for k, v in row.items()})
    lines = [
        "# Balloon benchmark summary",
        "",
        "| Workload | Iter | OK | Wall (ms) | Write aavg (ms) | STREAM Copy (MB/s) | Reclaim (ms) | Reclaimed (KiB) | Touch1 (ms) | Touch2 (ms) | FTQ med / min | Peak granted (KiB) | Live |",
        "| --- | ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: | ---: |",
    ]
    for r in rows:
        ftq_cell = f"{r['ftq_median']:.0f} / {r['ftq_min']}" if "ftq_median" in r else ""
        wall = r.get("total_wall_ms", r.get("sandbox_wall_ms_max", ""))
        lines.append(
            f"| {r['workload']} | {r['iter']} | {r['ok']} | {wall} | "
            f"{r.get('write_aavg_mean_ms', '')} | {r.get('stream_copy_best_mbs', '')} | "
            f"{r.get('reclaim_ms', '')} | {r.get('reclaimed_kib', '')} | "
            f"{r.get('touch1_ms', '')} | {r.get('touch2_ms', '')} | "
            f"{ftq_cell} | {r.get('peak_granted_kib', '')} | {r.get('grant_live_pages', '')} |"
        )
    (out_dir / "summary.md").write_text("\n".join(lines) + "\n")


def main():
    parser = argparse.ArgumentParser(description="Run Kernelet balloon benchmarks serially under KVM.")
    parser.add_argument("--out", required=True, help="Output directory for logs and summary files.")
    parser.add_argument("--workloads", default=",".join(WORKLOADS_DEFAULT), help="Comma-separated workload list.")
    parser.add_argument("--linux-dir", default=str(KERNELET / ".build/linux-6.16-balloon-fpu"), help="Patched Linux build directory.")
    parser.add_argument("--base-initramfs", default=str(REPO / "target/osdk/asterinas/initramfs.cpio.gz"), help="Base Asterinas guest initramfs.")
    parser.add_argument("--vcpus", type=int, default=4)
    parser.add_argument("--host-mem-gib", type=int, default=8)
    parser.add_argument("--initial-mib", type=int, default=128)
    parser.add_argument("--max-mib", type=int, default=2048)
    parser.add_argument("--shrink-mib", type=int, default=1024)
    parser.add_argument("--iters", type=int, default=1)
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument("--pin-cpus", default="", help="Host CPU list passed to taskset -c.")
    parser.add_argument("--jobs", type=int, default=8)
    parser.add_argument("--skip-build", action="store_true")
    args = parser.parse_args()

    out_dir = Path(args.out).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    build_dir = KERNELET / ".build/balloon-bench"
    build_dir.mkdir(parents=True, exist_ok=True)
    linux_dir = Path(args.linux_dir).resolve()
    bzimage = linux_dir / "arch/x86/boot/bzImage"
    guest_archive = build_dir / "bench.cpio"
    host_bench = build_dir / "host_bench"

    if not args.skip_build:
        sources = ensure_sources(build_dir / "src")
        bins = build_guest_bins(sources, build_dir)
        build_guest_initramfs(Path(args.base_initramfs).resolve(), bins, guest_archive)
        host_bench = build_host_components(linux_dir, build_dir, args.jobs)

    workloads = [w.strip() for w in args.workloads.split(",") if w.strip()]
    rows = []
    for name in workloads:
        for iteration in range(1, args.iters + 1):
            spec = workload_spec(name, args)
            spec["name"] = name
            run_dir = out_dir / f"{name}-{iteration}"
            run_dir.mkdir(parents=True, exist_ok=True)
            host_cpio = package_host_initramfs(
                run_dir,
                build_dir,
                linux_dir,
                guest_archive,
                host_bench,
                spec,
                args.vcpus,
            )
            host_log = run_dir / "host-console.log"
            status_log = run_dir / "host-status.log"
            serial_log = run_dir / "serial.log"
            for p in (host_log, status_log, serial_log):
                p.unlink(missing_ok=True)
            host_cpus = args.vcpus if spec["nr_sandboxes"] == 1 else max(args.vcpus, 6)
            qemu = []
            if args.pin_cpus:
                qemu.extend(["taskset", "-c", args.pin_cpus])
            qemu.extend([
                "qemu-system-x86_64",
                "-enable-kvm",
                "-cpu",
                "Icelake-Server,-pcid,+x2apic,-la57,+invtsc,-pku",
                "-machine",
                "q35,kernel-irqchip=split",
                "-smp",
                str(host_cpus),
                "-m",
                f"{args.host_mem_gib}G",
                "-display",
                "none",
                "-no-reboot",
                "-monitor",
                "none",
                "-kernel",
                str(bzimage),
                "-initrd",
                str(host_cpio),
                "-append",
                "console=ttyS0 panic=-1 ibt=off mitigations=off hugepages=0 transparent_hugepage=never",
                "-chardev",
                f"file,id=terminal,path={host_log}",
                "-serial",
                "chardev:terminal",
                "-chardev",
                f"file,id=hoststatus,path={status_log}",
                "-serial",
                "chardev:hoststatus",
                "-chardev",
                f"file,id=workload,path={serial_log}",
                "-serial",
                "chardev:workload",
            ])
            t0 = time.monotonic()
            rc = subprocess.run(qemu, timeout=args.timeout, check=False).returncode
            wall = round((time.monotonic() - t0) * 1000.0, 1)
            row = parse_run_logs(name, host_log, status_log, serial_log)
            row["iter"] = iteration
            row["qemu_rc"] = rc
            row["qemu_wall_ms"] = wall
            rows.append(row)
            print(f"[{name} #{iteration}] ok={row['ok']} qemu_rc={rc} wall={wall}ms", flush=True)
            write_reports(out_dir, rows)


if __name__ == "__main__":
    main()
