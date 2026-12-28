# Summary

[How to read this book](README.md)

# Introduction

- [Kernelets on Linux](introduction/README.md)
- [Why a kernel of your own](introduction/why-a-kernel-of-your-own.md)
- [The first kernel we will run](introduction/the-first-kernel-we-will-run.md)

# Design

- [System design](design/README.md)
- [The endovisor UAPI](design/the-endovisor-uapi.md)
- [The kernelet ABI](design/the-kernelet-abi.md)
- [Carrier hooks and patch overview](design/carrier-hooks.md)
- [Carriers](design/carriers.md)
- [Two stacks](design/two-stacks.md)
- [Into user mode and back](design/into-user-mode-and-back.md)
- [Tasks and virtual CPUs](design/tasks-and-virtual-cpus.md)
- [Virtual interrupts](design/virtual-interrupts.md)
- [Sharing a processor politely](design/sharing-a-processor-politely.md)
- [Stopping a kernelet](design/stopping-a-kernelet.md)
- [Tenant memory on Linux's page tables](design/tenant-memory-on-linux-page-tables.md)
- [What vOSTD adds on top](design/what-vostd-adds-on-top.md)
- [What it costs](design/what-it-costs.md)

- [Design proposals](design/proposals/README.md)
    - [Design proposal template](design/proposals/template.md)
    - [2026-10-31 Reduce syscall overhead](design/proposals/2026-10-31-reduce-syscall-overhead.md)
    - [2026-11-08 TypedIO](design/proposals/2026-11-08-typed-io.md)
    - [2026-11-09 FPU state management](design/proposals/2026-11-09-fpu-state-management.md)
    - [2026-12-18 TypedIO Vsock](design/proposals/2026-12-18-typed-io-vsock.md)
    - [2026-12-18 TypedIO Block](design/proposals/2026-12-18-typed-io-block.md)
    - [2026-12-25 TypedIO Net](design/proposals/2026-12-25-typed-io-net.md)

- [TypedIO API Reference](typedio/README.md)
    - [Shared protocols](typedio/protocols/common.md)
        - [Block protocol](typedio/protocols/block.md)
        - [Vsock protocol](typedio/protocols/vsock.md)
    - [vOSTD devices and queues](typedio/vostd/device-and-queue.md)
        - [DMA buffers](typedio/vostd/dma.md)
        - [Byte pipes](typedio/vostd/byte-pipe.md)
    - [Host framework](typedio/framework/backend-api.md)
    - [Device drivers]()
        - [Block driver](typedio/drivers/block.md)
        - [Vsock driver](typedio/drivers/vsock.md)

# Endovisor

- [Endovisor interfaces](endovisor/README.md)

# runkl

- [runkl overview](runkl/README.md)
- [Developer guide](runkl/developer-guide.md)
- [runkl: an OCI runtime for Asterinas kernelets](runkl/runkl-design.md)
- [Current runkl limitations](runkl/limitation.md)
- [OCI Linux settings in runkl](runkl/oci-linux-settings.md)
- [Filesystem backends and host mounts](runkl/host-bind-mounts.md)
- [Cgroup mounts in runkl](runkl/cgroup-mounts.md)
- [Network namespaces in runkl](runkl/network-namespaces.md)
- [PID namespaces in runkl](runkl/pid-namespaces.md)
- [OCI compatibility in runkl](runkl/oci-compatibility.md)

# vOSTD

- [vOSTD API](vostd/README.md)
