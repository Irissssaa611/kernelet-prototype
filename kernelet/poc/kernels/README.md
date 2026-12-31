# kernels: the kernels proper

The seven kernels below share [`poc-ostd`](ostd/README.md) as their `ostd` dependency. This crate reexports [vOSTD](../../vostd/README.md) and registers the OSDK frame and heap allocators once per image.

Five kernels embed a tenant program (`<name>.S`, assembled by the Makefile into `<name>/<name>`). The PIE test runs entirely in kernel mode. From the Kernelet root, `make -C poc test` runs the suite. A single target such as `make -C poc hello` builds the image, boots it and checks the serial log. The Makefile's `KLET_KERNEL` variable selects the kernel.

| directory | the kernel | the book |
|---|---|---|
| `hello/` | the unmodified OSDK 100-line Hello World example | [The first kernel we will run](../../book/src/introduction/the-first-kernel-we-will-run.md) |
| `pie/` | concurrent instances of one PIE kind, sharing physical code pages while checking private initialized data, BSS and relocated pointers; destroy and replace an instance while another runs | [Endovisor UAPI] |
| `probe/` | demand paging, a refused allocation, exceptions that are not page faults, and the kills and signals that end a sandbox | [User mode], [Stopping a kernelet] |
| `yield/` | host progress during guarded computation under all three Linux preemption models | [Virtual interrupts], [Processor sharing] |
| `sched/` | a scheduler of the kernelet's own, fairness and performance measurements | [Tasks and virtual CPUs], [Measurements] |
| `mem/` | frame and heap allocation, balloon growth and reclaim, tenant memory on Linux page tables, and its measurements | [Tenant memory], [vOSTD memory management], [Measurements] |
| `panic/` | `make -C poc panic-test` verifies sandbox termination under abort and cleanup under unwind | panic recovery |

[Endovisor UAPI]: ../../book/src/design/the-endovisor-uapi.md
[User mode]: ../../book/src/design/into-user-mode-and-back.md
[Tasks and virtual CPUs]: ../../book/src/design/tasks-and-virtual-cpus.md
[Virtual interrupts]: ../../book/src/design/virtual-interrupts.md
[Processor sharing]: ../../book/src/design/sharing-a-processor-politely.md
[Stopping a kernelet]: ../../book/src/design/stopping-a-kernelet.md
[Tenant memory]: ../../book/src/design/tenant-memory-on-linux-page-tables.md
[vOSTD memory management]: ../../book/src/design/what-vostd-adds-on-top.md
[Measurements]: ../../book/src/design/what-it-costs.md
