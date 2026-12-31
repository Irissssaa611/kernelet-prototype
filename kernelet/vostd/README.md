# vostd: the OSTD-shaped API, virtualized

vOSTD provides the OSTD API for kernels running as kernelets on Linux. Asterinas depends on the `vostd` package and registers the OSDK frame and heap allocators in [`aster-core`](../../kernel/core/src/vm/mod.rs). The teaching kernels use [`poc-ostd`](../poc/kernels/ostd/README.md) as `ostd`. It reexports vOSTD and registers the same allocators, so the [100-line kernel](../poc/kernels/hello/README.md) builds unchanged.

vOSTD implements a subset of Asterinas’s OSTD API. The shared frame and heap code provides the same allocation and ownership interfaces on both platforms. The `ostd::klet` module exposes kernelet-specific services and test hooks. The grant counters `total_frames`, `frames_in_use` and `peak_frames_in_use` in `ostd::mm::frame::allocator` are also vOSTD extensions.

The image ABI (`src/abi.rs`) defines the service table, host entry points into the kernelet, boot arguments and shared records for virtual CPUs and address spaces. vOSTD calls the endovisor through the service table and never calls a Linux symbol directly.

Linux supplies the page tables and flushes translations. vOSTD edits the leaf entries directly. It reuses OSTD’s `VmReader`, `VmWriter` and x86 fallible memory operations. Linux redirects supervisor faults on tenant addresses to vOSTD, which calls OSTD’s page fault handler and uses its exception table to recover from unresolved accesses. The task layer, scheduler interface, context switch and synchronization primitives also come from OSTD. The book explains vOSTD in [The kernelet ABI](../book/src/design/the-kernelet-abi.md), [Tasks and virtual CPUs](../book/src/design/tasks-and-virtual-cpus.md), [Virtual interrupts](../book/src/design/virtual-interrupts.md), [Sharing a processor politely](../book/src/design/sharing-a-processor-politely.md), and [What vOSTD adds on top](../book/src/design/what-vostd-adds-on-top.md).

## How it is built

Never on its own: the top-level `make image` builds it together with one kernel proper (`KLET_KERNEL=hello`, the default) for `x86_64-unknown-none`, with `-Zbuild-std`, a static relocation model, the kernel code model and no red zone, and pre-links the result into the image, `.build/<kernel>.image`, a file of its own, which the holder registers as a kind and the endovisor loads and relocates. The endovisor publishes the task stack size and the bounds of each vCPU’s bootstrap stack in the vCPU record. After the first task switch, vOSTD uses that bootstrap stack for virtual interrupt callbacks.

## Files

| file | what it is | related reading |
|---|---|---|
| `Cargo.toml` | the crate and its OSTD-compatible dependencies, including the panic unwinder | [Kernel dependencies] |
| `src/lib.rs` | the crate root; `kernelet_entry` (vCPU 0) and `vcpu_entry` (the others) | [Kernelet ABI], [Tasks and virtual CPUs] |
| `src/abi.rs` | the image ABI: `BootArgs`, `Services`, `EntryTable`, `VcpuRec`, `SpaceRec`, `MemStats`, `kernelet_entry_table` | [Kernelet ABI] |
| `src/vcpu.rs` | finding the vCPU record without a call (`vrec`), the upcall stub `klet_virq_entry` and `klet_virq_body`, idle, kick, `vcpu_on_spin`; `publish_stack_limit`, which tells the endovisor the bound of the current kernelet stack | [Two stacks], [Tasks and virtual CPUs], [Virtual interrupts], [Processor sharing] |
| `src/klet.rs` | test counters and the hook that makes `vm_alloc_page_tables` sleep | [vOSTD memory management], [Measurements] |
| `src/typed_io.rs` | Raw TypedIO service and user-copy fault resolution | [TypedIO](../book/src/typedio/README.md) |
| `src/irq/line.rs` | Virtual device-line ownership, callbacks, and transport cleanup | [TypedIO interrupts](../book/src/typedio/interrupts.md) |
| `src/mm/dma.rs` | DMA-compatible storage over retained untyped frames | [Kernelet buffers](../book/src/typedio/kernelet-buffers.md) |
| `src/console.rs` | `println!`, line-buffered onto the `log_write` service | [Kernelet ABI] |
| `src/panic.rs`, `src/panic_dispatch.rs` | OSTD's shared panic API and the dispatcher to the kernel's handler; abort stops the sandbox | [Stopping a kernelet] |
| `src/power.rs` | `poweroff`: the `stop` service | [Stopping a kernelet] |
| `src/time.rs` | the clock, read from the cycle counter directly | [Virtual interrupts] |
| `src/error.rs`, `src/prelude.rs` | real OSTD's error type and prelude | [The first kernel we will run] |
| `src/utils.rs` | a spin-initialised `Once`, so that vOSTD has no other dependency | – |
| `src/user.rs` | `UserMode`, its hooks and return reasons | [User mode] |
| `src/arch/cpu/context.rs` | `UserContext`, its `execute` loop over `user_run`, CPU exceptions, the tenant x86 `FpuContext` in `fpu.rs` | [User mode], [Tasks and virtual CPUs] |
| `src/arch/trap.rs` | `RawUserContext::run`, the call of `user_run` | [User mode] |
| `src/arch/mod.rs` | the architecture module: x86-64 only, and `read_tsc` | [Virtual interrupts] |
| `src/arch/cpu/mod.rs` | the CPU module: `context` | [User mode] |
| `src/task/preempt/cpu_local/irq.rs` | interrupt masking: the vCPU record's `irq_off` | [Virtual interrupts] |
| `src/arch/mm.rs` | x86-64 paging constants, active address space and fault recovery for OSTD's user memory operations | [Tenant memory] |
| `src/arch/task/mod.rs`, `src/arch/task/switch.S` | x86-64 task context and context-switch assembly shared with OSTD | [Two stacks], [Tasks and virtual CPUs] |
| `src/boot/mod.rs` | the boot information: the sandbox's command line | [Kernelet ABI] |
| `src/boot/smp.rs` | starting the other virtual CPUs with `vcpu_boot` | [Tasks and virtual CPUs] |
| `src/cpu/mod.rs`, `src/cpu/local.rs` | `CpuId`, indexed CPU-local objects and the carrier-local `cpu_local_cell!` template | [Tasks and virtual CPUs] |
| `src/irq/mod.rs` | `disable_local` and `DisabledLocalIrqGuard`; interrupt or task level | [Virtual interrupts] |
| `src/sync/spin.rs` | OSTD's spin lock, telling the host after a long spin; `r2`, guest spin-lock tracking for idle, user entry and deferred teardown | [Processor sharing], [vOSTD memory management] |
| `src/sync/wait.rs` | wait queues shared with OSTD through a relative symbolic link | [Tasks and virtual CPUs] |
| `src/sync/guard.rs`, `src/sync/mod.rs` | lock guard behaviors, ported | [Tasks and virtual CPUs] |
| `src/task/mod.rs`, `src/task/processor.rs` | OSTD's task layer: `Task`, `switch_to_task`, `after_switching_to` | [Tasks and virtual CPUs] |
| `src/task/kernel_stack.rs` | `KernelStack`: kernelet stacks from the endovisor's pool | [Two stacks] |
| `src/task/atomic_mode.rs` | `might_sleep` and atomic mode, which here is the vCPU record's two facts | [Tasks and virtual CPUs] |
| `src/task/preempt/` | the preemption word in the vCPU record, `inc_guard_count`, `dec_guard_count`, `irq_mask`, `inc_irq_guard_count`, `dec_irq_guard_count`; the guard; `halt_cpu` | [Tasks and virtual CPUs], [Processor sharing] |
| `src/task/scheduler/` | scheduler injection, `might_preempt`, `reschedule`, `vcpu_idle_loop`, the default FIFO scheduler, and OSTD's shared task scheduling information | [Tasks and virtual CPUs] |
| `src/task/utils.rs` | task helper shared with OSTD | – |
| `src/timer/mod.rs`, `src/timer/jiffies.rs` | tick callbacks, run by the TICK virtual interrupt; `Jiffies` computed from the clock | [Virtual interrupts] |
| [`src/mm/mod.rs`](src/mm/README.md) | sandbox addresses (`Paddr`) in the reserved range and host physical addresses (`HostPaddr`) in Linux page tables | [Kernelet ABI] |
| [`src/mm/frame/`](src/mm/frame/README.md) | grant layout, page metadata, frame ownership, allocation and accounting | [Kernelet ABI], [vOSTD memory management] |
| [`src/mm/heap/`](src/mm/heap/README.md) | OSTD's Rust allocation dispatcher, slabs and heap slots backed by grant pages | [Kernelet ABI] |
| `src/mm/backend.rs` | `Backend` and the host services for switching spaces, managing page tables and flushing translations | [Tenant memory] |
| `src/mm/vm_space.rs` | `VmSpace`, `Cursor`, `CursorMut`, the range lock and the retire list | [Tenant memory], [vOSTD memory management] |
| `src/mm/page_table.rs` | page-table walks and leaf entry updates through Linux's direct map | [vOSTD memory management] |
| [`src/mm/io/`](src/mm/io/README.md) | OSTD's `VmReader`, `VmWriter` and copy routines operating on the current task's user addresses | [vOSTD memory management] |
| `src/mm/tlb.rs` | `TlbFlusher`, dispatched as `vm_flush` | [vOSTD memory management] |
| `src/mm/page_prop.rs` | page flags and mapping properties shared with OSTD | [Tenant memory] |

[Kernel dependencies]: ../book/src/introduction/why-a-kernel-of-your-own.md#a-kernel-in-two-layers
[The first kernel we will run]: ../book/src/introduction/the-first-kernel-we-will-run.md
[Kernelet ABI]: ../book/src/design/the-kernelet-abi.md
[Two stacks]: ../book/src/design/two-stacks.md
[User mode]: ../book/src/design/into-user-mode-and-back.md
[Tasks and virtual CPUs]: ../book/src/design/tasks-and-virtual-cpus.md
[Virtual interrupts]: ../book/src/design/virtual-interrupts.md
[Processor sharing]: ../book/src/design/sharing-a-processor-politely.md
[Stopping a kernelet]: ../book/src/design/stopping-a-kernelet.md
[Tenant memory]: ../book/src/design/tenant-memory-on-linux-page-tables.md
[vOSTD memory management]: ../book/src/design/what-vostd-adds-on-top.md
[Measurements]: ../book/src/design/what-it-costs.md

TypedIO extensions include `ostd::typed_io`, the raw service and copy-fault boundary, and `ostd::typed_io::register_cleanup`, which connects transport cleanup to device IRQs and timer ticks.

`build.rs` imports `KLET_VERSION` and generates IRQ/service constants from the TypedIO ABI source without a crate dependency on TypedIO.
