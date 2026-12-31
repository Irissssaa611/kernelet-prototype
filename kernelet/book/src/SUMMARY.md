# Summary

[How to read this book](README.md)

# Introduction

- [Kernelets on Linux](introduction/README.md)
- [Why a kernel of your own](introduction/why-a-kernel-of-your-own.md)
- [Threat model and trust boundaries](introduction/threat-model.md)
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
    - [2026-11-08 TypedIO review draft](design/proposals/2026-11-08-typed-io-review.md)
    - [2026-11-28 Physical memory management in Kernelet](design/proposals/2026-11-28-managing-physical-pages-on-linux.md)
    - [2026-12-18 TypedIO Vsock](design/proposals/2026-12-18-typed-io-vsock.md)
    - [2026-12-18 TypedIO Block](design/proposals/2026-12-18-typed-io-block.md)
    - [2026-12-25 TypedIO Net](design/proposals/2026-12-25-typed-io-net.md)
    - [Proposed TypedIO API Reference](typedio-api/README.md)
        - [Shared protocols](typedio-api/protocols/common.md)
            - [Block protocol](typedio-api/protocols/block.md)
            - [Vsock protocol](typedio-api/protocols/vsock.md)
        - [vOSTD devices and queues](typedio-api/vostd/device-and-queue.md)
            - [DMA buffers](typedio-api/vostd/dma.md)
            - [Byte pipes](typedio-api/vostd/byte-pipe.md)
        - [Host framework](typedio-api/framework/backend-api.md)
        - [Device drivers]()
            - [Block driver](typedio-api/drivers/block.md)
            - [Vsock driver](typedio-api/drivers/vsock.md)

# Endovisor

- [Endovisor interfaces](endovisor/README.md)
- [Carrier scheduling isolation and time slice extensions](endovisor/carrier-scheduling.md)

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
- [vCPU-local state](vostd/vcpu-local-state.md)
- [FPU state management](vostd/fpu-state-management.md)

# TypedIO

- [TypedIO](typedio/README.md)
- [One request from end to end](typedio/one-request-from-end-to-end.md)
- [Where the backend lives](typedio/where-the-backend-lives.md)
- [Protocols and messages](typedio/protocols-and-messages.md)
- [Device discovery and configuration](typedio/discovery-and-configuration.md)
- [Kernelet buffers](typedio/kernelet-buffers.md)
- [Request submission and completion](typedio/requests-and-completions.md)
- [Backend framework](typedio/backend-framework.md)
- [Byte pipes and reservations](typedio/byte-pipes.md)
- [Interrupt delivery and completion draining](typedio/interrupts.md)
- [Lifetime and resource bounds](typedio/lifetime-and-resource-bounds.md)
- [TypedIO Vsock](typedio/vsock.md)
- [TypedIO Block](typedio/block.md)
- [Future devices](typedio/future-devices.md)
- [Alternatives and related work](typedio/alternatives-and-related-work.md)
- [Performance hypotheses and validation](typedio/performance-and-validation.md)
- [Performance results](typedio/performance-results.md)
- [Implementation status](typedio/implementation-status.md)
- [Open questions](typedio/open-questions.md)
