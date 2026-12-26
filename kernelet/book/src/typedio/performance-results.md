# Performance results

This chapter reports end-to-end measurements of TypedIO Vsock and TypedIO Block. Each device is compared with the VirtIO device that does the same job in a standalone Asterinas virtual machine and in a Linux virtual machine. The [previous chapter](performance-and-validation.md) states the hypotheses that these measurements test.

All numbers come from one machine and are medians of three runs unless a table says otherwise. They show how the systems rank on that machine. They are not predictions for other hardware.

## Environment

| | |
|---|---|
| Processor | Intel Xeon E3-1270 v6, 4 cores and 8 threads, 3.8 GHz, 8 MiB L3 cache |
| Memory | 31 GiB |
| Bare-metal kernel | Linux 6.8, with KVM |
| Virtual machine monitor | QEMU 8.2.2 |
| Requested virtual CPU models | TypedIO and all Block VMs: `Icelake-Server,-pcid,+x2apic,-la57,+invtsc,-pku`; VirtIO Vsock VMs: `Icelake-Server,+x2apic,+vmx`; machine: `q35,kernel-irqchip=split` |
| Linux in the virtual machines | 6.16, built from the configuration of the Asterinas benchmark image |
| Asterinas builds | `release-lto` profile for the kernelet and for the standalone kernel |

These are requested QEMU CPU models, not a record of effective guest feature flags. KVM cannot expose unsupported Ice Lake features on this Kaby Lake host; QEMU filters unavailable features. Effective guest flags were not retained with these results, so the same model string on newer hardware need not produce the same feature set.

Three systems are measured.

- **Kernelet.** A virtual machine runs Linux 6.16 with the endovisor. Asterinas runs in it as a kernelet, and its devices are TypedIO devices whose backends are in the endovisor.
- **Standalone Asterinas.** A virtual machine runs Asterinas on OSTD. Its devices are VirtIO devices whose backends are QEMU and the bare-metal kernel.
- **Linux.** A virtual machine runs Linux 6.16 with the same VirtIO devices. Asterinas’s VirtIO drivers are not tuned, so this system shows what a mature VirtIO driver achieves on the same devices.

The three systems therefore run under one level of hardware virtualization. A kernelet’s device backend is one function call away, in the Linux kernel of the same virtual machine. For Vsock the kernelet’s entire device path stays inside that virtual machine. For Block the endovisor drives the virtual machine’s own VirtIO disk, so the kernelet also pays the exits and interrupt injections needed to reach QEMU, plus the extra Linux layer.

## TypedIO Vsock

### Method

All three guests build the same benchmark source (now `endovisor/userspace/vsock-bench.c`), which uses `AF_VSOCK` stream sockets and blocking `read` and `write`. The kernelet fixture and Linux guest use a static binary; standalone Asterinas uses the dynamically linked Nix build driven by `../test/initramfs/src/benchmark/vsock/stream/run.sh`. Each peer runs on the host side of its device.

| | Kernelet | Standalone Asterinas and Linux |
|---|---|---|
| Guest device | TypedIO Vsock | VirtIO Vsock, driven by Asterinas’s driver or by Linux’s |
| Device backend | The endovisor’s Vsock backend | `vhost-vsock` in the bare-metal kernel |
| Host peer | `klet-vsock-bench` on `/dev/klet-vsock`, in the virtual machine’s Linux | `vsock-host-bench` on `AF_VSOCK`, on the bare-metal Linux |
| Processors | The kernelet’s vCPUs, plus one additional VM vCPU for the host peer | The guest’s vCPUs; the peer and the `vhost` thread run on bare-metal Linux |

The stream cases move 8 GiB in one direction in messages of one size, from 4 KiB to 1 MiB. Both sides allocate and touch their buffers before the clock starts and do not generate or check a pattern, so the figures measure the transport. The round-trip case sends a 64-byte message and waits for its 64-byte echo, 200,000 times, on one connection.

Each configuration ran three times, and the tables give the median. For TypedIO, the runs of a stream case stayed within 6% of their median, with one exception noted below, and the round-trip rates within 16%. For VirtIO on Linux, every case stayed within 10%. For VirtIO on Asterinas, most cases stayed within 10%, and a few two-vCPU cases varied by up to 43%.

TypedIO Vsock [spins for up to 20 microseconds](vsock.md#data-path-and-waiting-policy) before a blocked reader or writer sleeps. The tables report TypedIO with that default and with spinning disabled on both sides.

The two VirtIO virtual machines have 8 GiB of memory and use the standalone kernel’s default CPU model, `Icelake-Server,+x2apic,+vmx`. The kernelet’s virtual machine uses the model in the environment table, which hides PCID.

### One guest vCPU

Throughput in MiB/s; the last two columns are the ratios of TypedIO with spinning to VirtIO on Asterinas and to VirtIO on Linux.

| Direction | Message | VirtIO, Asterinas | VirtIO, Linux | TypedIO, no spin | TypedIO | To Asterinas | To Linux |
|---|---:|---:|---:|---:|---:|---:|---:|
| Guest to host | 4 KiB | 702 | 1,172 | 6,167 | 6,419 | 9.1× | 5.5× |
|  | 16 KiB | 988 | 2,349 | 13,908 | 13,961 | 14.1× | 5.9× |
|  | 64 KiB | 971 | 5,072 | 21,172 | 21,194 | 21.8× | 4.2× |
|  | 256 KiB | 1,003 | 5,034 | 20,889 | 21,332 | 21.3× | 4.2× |
|  | 1 MiB | 976 | 5,092 | 10,831 | 10,817 | 11.1× | 2.1× |
| Host to guest | 4 KiB | 821 | 1,880 | 6,227 | 6,072 | 7.4× | 3.2× |
|  | 16 KiB | 2,875 | 3,352 | 16,124 | 16,374 | 5.7× | 4.9× |
|  | 64 KiB | 3,502 | 2,928 | 22,823 | 22,967 | 6.6× | 7.8× |
|  | 256 KiB | 3,582 | 2,900 | 21,611 | 21,441 | 6.0× | 7.4× |
|  | 1 MiB | 3,416 | 2,943 | 10,658 | 10,889 | 3.2× | 3.7× |

| | VirtIO, Asterinas | VirtIO, Linux | TypedIO, no spin | TypedIO | To Asterinas | To Linux |
|---|---:|---:|---:|---:|---:|---:|
| 64-byte round trips per second | 58,078 | 50,614 | 75,266 | 717,336 | 12.4× | 14.2× |

One of the three host-to-guest runs at 256 KiB with spinning measured 14,094 MiB/s; the other two measured 21,441 and 22,240.

### Two guest vCPUs

| Direction | Message | VirtIO, Asterinas | VirtIO, Linux | TypedIO, no spin | TypedIO | To Asterinas | To Linux |
|---|---:|---:|---:|---:|---:|---:|---:|
| Guest to host | 4 KiB | 472 | 950 | 6,281 | 6,547 | 13.9× | 6.9× |
|  | 16 KiB | 966 | 2,108 | 13,510 | 14,501 | 15.0× | 6.9× |
|  | 64 KiB | 893 | 4,730 | 20,932 | 21,236 | 23.8× | 4.5× |
|  | 256 KiB | 957 | 4,636 | 20,648 | 21,152 | 22.1× | 4.6× |
|  | 1 MiB | 931 | 4,819 | 10,753 | 10,695 | 11.5× | 2.2× |
| Host to guest | 4 KiB | 605 | 1,823 | 5,864 | 5,933 | 9.8× | 3.3× |
|  | 16 KiB | 2,559 | 3,304 | 15,583 | 15,784 | 6.2× | 4.8× |
|  | 64 KiB | 3,256 | 3,161 | 23,253 | 22,441 | 6.9× | 7.1× |
|  | 256 KiB | 3,520 | 2,877 | 21,537 | 21,744 | 6.2× | 7.6× |
|  | 1 MiB | 3,405 | 2,756 | 10,772 | 10,742 | 3.2× | 3.9× |

| | VirtIO, Asterinas | VirtIO, Linux | TypedIO, no spin | TypedIO | To Asterinas | To Linux |
|---|---:|---:|---:|---:|---:|---:|
| 64-byte round trips per second | 56,715 | 44,840 | 73,800 | 803,603 | 14.2× | 17.9× |

### Reading the Vsock results

**Bulk throughput is 2 to 8 times that of VirtIO Vsock on Linux.** A TypedIO stream costs each side one copy between its buffer and the pipe and, while both sides keep up, no notification. A VirtIO stream costs a copy into a packet buffer, a queue notification that leaves the virtual machine, the `vhost` thread’s copy into the host socket, and an interrupt injected for each batch of used buffers. Linux’s driver is mature, and it still peaks at about 5 GiB/s from guest to host and 3.3 GiB/s from host to guest, where TypedIO reaches 21 to 22 GiB/s at its best message sizes. The smallest ratio, 2.1 times, is for 1 MiB messages from guest to host, where the pipe’s capacity limits TypedIO.

**Asterinas’s VirtIO Vsock driver is much the weaker baseline from guest to host.** In that direction it stays near 1 GiB/s for messages of 16 KiB and larger, but reaches only 702 MiB/s with one vCPU and 472 MiB/s with two at 4 KiB. Its large-message rate is about a fifth of Linux’s, so TypedIO’s ratio to it is 9 to 24 times. From host to guest, Asterinas’s driver is the faster of the two at 64 KiB and above and the slower at 4 and 16 KiB. In 64-byte round trips Asterinas’s driver is also ahead of Linux’s by 15% with one vCPU and 26% with two. The ratios to Linux are therefore the ones to quote for TypedIO against VirtIO; the ratios to Asterinas say what an Asterinas guest gains by running as a kernelet today.

**TypedIO throughput peaks at 64 to 256 KiB.** Below that, the cost of a system call per message limits both sides. At 1 MiB a message is as large as the pipe, whose default capacity is 1 MiB, so the writer fills the pipe and the reader empties it in turn and their copies no longer overlap.

**Spinning decides request-response latency and nothing else.** With spinning, a 64-byte round trip takes about 1.4 microseconds, and without it about 13. In a request-response exchange each side blocks once per message, so each message costs a notification, a virtual interrupt, and a wake-up unless the waiting side is still polling when the message arrives. Bulk transfers rarely block, so spinning changes them by less than the run-to-run variation. Without spinning, TypedIO still completes 1.3 times as many round trips as VirtIO on Asterinas and 1.5 times as many as VirtIO on Linux.

**The spinning result needs a spare processor.** The TypedIO VM had an extra vCPU, but no threads were pinned. On this 4-core, 8-thread machine, peers and vCPU threads could migrate or share a physical core; dedicated placement was not established. When the two sides share one processor, the side that waits cannot be answered while it spins, so spinning cannot help; that configuration was not measured.

**A second vCPU changes little.** One connection keeps one guest task and one host task busy, so the second vCPU has nothing to run. The experiment says nothing about many connections; the [router locking scheme](vsock.md#data-path-and-waiting-policy) still needs a multi-connection scaling measurement.

**What the comparison does not isolate.** The kernelet differs from the two VirtIO guests in more than the device: its peer runs inside the virtual machine and uses a character device, while the peer of a VirtIO guest runs on bare metal and uses a socket. The figures compare the two complete paths that an application would use, and they do not attribute the difference to any single mechanism.

Two defects found during these measurements account for most of the distance between the first working implementation and these figures. The first implementation reached 175 MiB/s at 4 KiB and 2,900 round trips per second. [Lessons from TypedIO](performance-and-validation.md#lessons-from-typedio) describes both: a preemption request after every device interrupt, and an interrupt for every message.

## TypedIO Block

### Method

The three systems run the same programs on the same disk: a 2 GiB file on the bare-metal host, formatted as ext2 before each run and given to the virtual machine as a VirtIO block device. QEMU opens the file in its default cache mode, so the bare-metal page cache serves most requests and the device is about as fast as memory. That makes the software on the path the main cost, which is what this comparison is about; the figures say little about a physical disk.

| | Kernelet | Standalone Asterinas | Linux |
|---|---|---|---|
| File system | Asterinas ext2 | Asterinas ext2 | Linux ext2 |
| Block driver | TypedIO Block frontend | Asterinas VirtIO block driver | Linux VirtIO block driver |
| Path to QEMU | The endovisor’s file adapter, then the virtual machine’s Linux block layer and VirtIO block driver | Direct | Direct |
| Processors and memory | 1 vCPU and 4 GiB, in a virtual machine with 1 vCPU and 8 GiB | 1 vCPU and 8 GiB | 1 vCPU and 8 GiB |

On the kernelet, the launcher opens the virtual machine’s VirtIO disk with `O_DIRECT` and attaches it as a [TypedIO Block](block.md) device. A request therefore goes through one more layer than on the other two systems, and that layer is Linux’s. The kernelet does not skip any part of the path to QEMU.

The Block benchmark runner selects `SCHEME=iommu` by default for standalone Asterinas, adding a virtual IOMMU and DMA mapping cost. The `fio` workloads were also run without that device. The kernelet and Linux VMs had no virtual IOMMU; the Vsock runs also used none. All three Block VMs requested the Block CPU model in the environment table.

The workloads come from the Asterinas benchmark suite.

- **`fio`.** Sequential reads or writes of a 1 GiB file in 1 MiB blocks with the synchronous engine and one job. Each run warms up for 60 seconds and measures for 100. The direct cases open the file with `O_DIRECT`; the buffered cases use the guest’s page cache and synchronize the file when they close it.
- **`lmdd`.** Copies a 512 MiB file to another file on the same volume.
- **`lat_fs`.** Creates and then deletes files of 0 and of 10 KiB.
- **SQLite.** `speedtest1 --size 1000` on a database file on the volume.

Each workload ran three times on each system, in three passes over the whole list. A table cell is the median of those three runs. The Linux cells of the `fio` rows are medians of six runs, because Linux also ran in the passes with the IOMMU disabled.

### Results

Higher is better in every row except the last.

| Workload | Unit | Kernelet | Asterinas, IOMMU | Asterinas, no IOMMU | Linux |
|---|---|---:|---:|---:|---:|
| `fio` direct read | MB/s | 6,248 | 5,037 | 5,971 | 7,118 |
| `fio` direct write | MB/s | 1,434 | 910 | 1,294 | 1,044 |
| `fio` buffered read | MB/s | 13,875 | 15,934 | 15,768 | 14,677 |
| `fio` buffered write | MB/s | 10,767 | 11,678 | 11,678 | 4,480 |
| `lmdd` file copy | MB/s | 177 | 141 | | 1,812 |
| `lat_fs` 0 KiB, creations | per second | 61,836 | 68,775 | | 19,778 |
| `lat_fs` 0 KiB, deletions | per second | 275,730 | 301,281 | | 22,149 |
| `lat_fs` 10 KiB, creations | per second | 11,765 | 10,815 | | 17,202 |
| `lat_fs` 10 KiB, deletions | per second | 205,196 | 229,143 | | 20,032 |
| SQLite `speedtest1`, total | seconds | 101.1 | 95.5 | | 66.2 |

The same results as ratios of the kernelet to each other system, with times inverted so that a ratio above 1 always favors the kernelet:

| Workload | To Asterinas, IOMMU | To Asterinas, no IOMMU | To Linux |
|---|---:|---:|---:|
| `fio` direct read | 1.24× | 1.05× | 0.88× |
| `fio` direct write | 1.58× | 1.11× | 1.37× |
| `fio` buffered read | 0.87× | 0.88× | 0.95× |
| `fio` buffered write | 0.92× | 0.92× | 2.40× |
| `lmdd` file copy | 1.26× | | 0.10× |
| `lat_fs` 0 KiB, creations | 0.90× | | 3.13× |
| `lat_fs` 0 KiB, deletions | 0.92× | | 12.4× |
| `lat_fs` 10 KiB, creations | 1.09× | | 0.68× |
| `lat_fs` 10 KiB, deletions | 0.90× | | 10.2× |
| SQLite `speedtest1`, total | 0.94× | | 0.65× |

The kernelet’s runs stayed within 8% of the medians in this table. Direct writes also vary from day to day: they end in the bare-metal host’s page cache and its writeback, and later runs of the same kernelet build measured 1,161 and 1,194 MB/s where the three runs in the table measured 1,406 to 1,449. Each row compares runs made in the same passes, so compare along a row and not with a figure measured at another time. The other two systems varied more in a few rows. Standalone Asterinas with the IOMMU measured 843 to 1,177 MB/s for direct writes, and one of its runs of the 0 KiB case created 51,974 files per second. Linux measured 999 to 1,303 MB/s for direct writes and 4,077 to 4,617 MB/s for buffered writes, and one of its six direct-read runs measured 3,934 MB/s where the other five measured 6,608 to 7,270.

SQLite reports a time for each phase of its test. Five of them show where the kernelet gains and where it loses against standalone Asterinas:

| Phase | Kernelet (s) | Asterinas, IOMMU (s) | Linux (s) |
|---|---:|---:|---:|
| Selects by integer primary key | 3.40 | 2.74 | 2.18 |
| Selects by text primary key | 3.78 | 3.11 | 2.57 |
| Refill with `REPLACE` | 8.11 | 7.49 | 4.69 |
| One big update | 1.42 | 1.48 | 0.43 |
| Vacuum | 10.52 | 10.78 | 3.43 |

### Reading the Block results

**Workloads that reach the device on every operation are faster on the kernelet than on standalone Asterinas.** Direct reads are 1.24 times as fast and direct writes 1.58 times as fast as with the standalone benchmark’s IOMMU configuration. With the standalone IOMMU disabled, the advantage shrinks to 1.05 and 1.11 times. The file copy, which the standalone kernel ran only with its IOMMU, is 1.26 times as fast.

**That advantage is not a shorter path.** The kernelet’s requests cross TypedIO and then the same kind of VirtIO device that the standalone kernel drives itself. The kernelet is ahead because TypedIO, Linux’s block layer, and Linux’s VirtIO driver together cost less per megabyte than Asterinas’s VirtIO block driver and its DMA mappings do. The measurements do not divide that difference among the layers. What they do establish is that handing a request to Linux through TypedIO costs less than the gain from using Linux’s driver. On direct reads the kernelet reaches 88% of the throughput of Linux’s own ext2, so TypedIO, the Asterinas file system, and the kernelet itself together cost at most 12% on this workload.

**Workloads that stay in the page cache are slower on the kernelet.** Buffered `fio` reads are 13% slower than on standalone Asterinas, buffered writes 8% slower, and file creation and deletion mostly about 10% slower. These workloads issue few block requests per byte or per file. The same holds inside SQLite: the two select phases, which only read cached pages, take 21% and 24% longer on the kernelet, while the vacuum and the single large update, which write most, take 2% and 4% less. These rows compare a kernelet with a standalone kernel more than they compare block devices. Finding where the kernelet loses that time is outside TypedIO and has not been done.

**SQLite as a whole takes 6% longer on the kernelet.** The cached phases above outweigh the phases that write. TypedIO Block is not a performance improvement for this workload on this machine.

**The comparison with Linux mostly compares file systems.** Linux’s ext2 copies a file ten times as fast as Asterinas’s on either device and runs SQLite in two thirds of the time, while Asterinas’s ext2 creates and deletes empty files several times as fast and completes buffered writes more than twice as fast. These differences are about the same size on the kernelet and on the standalone kernel, so they belong to the file systems and not to the block device. The one row where the kernelet passes Linux through the device, direct writes at 1.37 times, also depends on how each file system issues an overwrite of 1 MiB and should not be read as TypedIO being faster than a native driver.

**What the comparison does not isolate.** The kernelet differs from standalone Asterinas in more than its block device: its kernel runs on vOSTD instead of OSTD, with different memory management, interrupt delivery, and timekeeping. No run used a copying adapter or a worker-only frontend, so the tables do not give the separate value of [page leases](kernelet-buffers.md) or of inline submission. A disk that is slower than memory would shrink every difference in the direct rows.

One change to the request path can be dated. The first frontend passed every BIO to a submission thread and completed BIOs from a second thread. It measured 4,552 MB/s for direct reads and 1,093 MB/s for direct writes in single runs. [Submitting from the caller when possible and completing from the interrupt callback](block.md#frontend-integration) produced the figures above, which are 37% and 31% higher.

## Reproducing the measurements

All commands run from `kernelet/` in the project’s development container, on an x86-64 host with KVM. The [benchmark README](../../../test/benchmark/README.md) describes the benchmark configuration and the checkout that the comparison needs.

The Vsock figures come from these commands; `SMP` selects the number of guest vCPUs.

```bash
# TypedIO Vsock, with and without spinning.
make typedio-vsock-bench SMP=1 BENCHMARK=vsock/stream
cp .build/typedio-vsock/bench-cpu1/results.csv .build/typedio-spin-cpu1.csv
ASTER_VSOCK_SPIN=0 ASTER_HOST_VSOCK_SPIN_US=0 \
    make typedio-vsock-bench SMP=1 BENCHMARK=vsock/stream
cp .build/typedio-vsock/bench-cpu1/results.csv .build/typedio-no-spin-cpu1.csv
# VirtIO Vsock on standalone Asterinas, then on Linux.
SMP=1 endovisor/userspace/bench-virtio-vsock.sh
GUEST=linux SMP=1 endovisor/userspace/bench-virtio-vsock.sh
```

Each TypedIO run overwrites `.build/typedio-vsock/bench-cpu1/results.csv`; the copies above preserve both configurations. The script prints the guest’s result lines and the host peers’ result lines. With `GUEST=linux` it boots the Linux built by `make benchmark-linux-baseline`, loads that kernel’s VirtIO Vsock modules, and runs the same guest program.

Follow the [benchmark README](../../../test/benchmark/README.md#comparing-asterinas-kernelets-standalone-asterinas-and-linux) for the disk comparison’s checkout, environment, and collector commands. It defines both runner invocations and their required arguments.

Each `_no_iommu` variant of a `fio` workload runs standalone Asterinas without its IOMMU. The `lat_fs` rates in the table are the third and fourth fields of the line that `lat_fs` prints for a file size; the suite’s own result for those two workloads is the second field, the number of files.

`make benchmark-linux-host benchmark-linux-baseline` builds the two Linux kernels first. The collector command in that README collects three passes of every eligible workload, including these.
