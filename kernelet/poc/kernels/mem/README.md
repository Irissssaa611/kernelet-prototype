# mem: tenant memory, tested and measured

This kernel exercises vOSTD's `VmSpace`. Linux allocates an address space without VMAs and supplies the page tables. vOSTD writes the leaf entries. The kernel follows Asterinas's memory operations. Fault-around maps a 64 KiB window under one cursor, fork copies mappings with a cursor loop, and protection changes use a `protect_next` loop followed by one flush. `ostd::klet` supplies counters for faults, service calls and range-lock waits, plus a test hook that makes `vm_alloc_page_tables` sleep in the host.

The `func` scenario starts with `check_grant`. It checks that the 4 MiB grant leaves 1,008 usable pages after reserving frame metadata, verifies contiguous segments and frame references, and checks that a failed heap reallocation preserves the original buffer. It then exhausts the grant, unmaps tenant pages and checks that the heap can reuse the released pages.

The `conc` scenario also tests cross-vCPU reclamation. While vCPU 0 exhausts the grant, vCPU 1 holds a single page, a three-page segment and an eight-page segment. On successive requests it returns the single page, drops the three-page segment intact, then releases the eight pages individually. Each time, vCPU 0 must recover the same range at its original address before requesting the next release. This tests whether three pages can be reused without a fourth free page and whether eight individually released pages can be coalesced while vCPU 1 waits. The test checks current and peak usage and finally reuses the eight pages one at a time.

The tests go by E-numbers in the code and the logs:

| mode | test | what it checks |
|---|---|---|
| `func` | `make -C poc mem-func` | Eagerly mapped pages take no fault on first access, and one tenant fault maps a sixteen-page window. Unmapping an aligned 2 MiB range detaches its L1 table and leaves the neighboring mapping usable, both directly and after `PROT_NONE` (E2). Reads after write protection take no faults, and a write faults once (E3). A map under a preemption guard succeeds without a guest task switch (E4). Changing to `PROT_NONE` and back preserves contents and accessed and dirty bits without mapping or unmapping pages. A protected read faults. Forking a protected page preserves contents and accessed and dirty bits (E10). Other checks cover partial copies and zero fills across page boundaries, fault addresses and access flags, atomic operations on read-only pages and address-space switches during interrupts. |
| `balloon` | `make -C poc mem-balloon` | Checks that host reclaim reduces the measured grant, then reaches `BALLOON_MAX_MIB` twice with another reclaim in between. Live mappings must retain their data. The default 4 MiB initial, 8 MiB maximum layout also checks that a small reclaimed block cannot hide a 2 MiB aligned run. |
| `r2` | `make -C poc mem-r2` | Linux sleeps in `vm_alloc_page_tables` while the guest holds a spin lock. The mapping succeeds and the guest task keeps its CPU (E5). |
| `conc` | `make -C poc mem-conc` | Copies racing with unmaps return the correct byte count, leave the uncopied suffix untouched and never observe data written after unmap. A contending cursor waits in `vm_wait` (E8). When a process exits during a copy into its memory, reused frames stay intact and the space is retired with interrupts off and drained later (E11). |
| `kill` | `make -C poc mem-kill` | E11: vCPU 1's carrier of a two-thread process is preempted by a competitor on its processor, sent `SIGTERM` and `SIGUSR1`, then 2000 rounds of `SIGQUIT`, `SIGABRT`, `SIGTSTP`, `SIGTTIN` and `SIGTTOU` (all ignored, and discarded when sent: it lives and runs, and none reaches its queue), stopped and continued (`SIGSTOP`, `SIGCONT`), then killed from outside while vCPU 0's thread faults in the same address space; the kill ends the whole sandbox cleanly. Meanwhile vCPU 1's tenant runs the rewind check: it counts in a register and in memory together, with a system call between batches, and a return to user mode that put back an earlier system call's registers would part the two |
| `killidle`, `killspin` | `make -C poc mem-kill` (its second and third boots) | vCPU 1's carrier killed with `SIGKILL` where Linux would not act on it by itself, because it is not on its way to user mode: asleep in `vcpu_idle` with nothing to run (`killidle`; the service path notices the kill), and running a kernel task that loops in kernelet code and calls no service (`killspin`; the guest return hook notices). Each kill must end the sandbox within two seconds, long before vCPU 0's tenant would have finished |
| `pressure` | `make -C poc mem-pressure` | E7: every entry survives Linux's reclaim while the guest swaps |
| `perf` | `make -C poc mem-perf` (measurement) | E6: first touch, map, protect, read after protect, copies. E9: fork of 64 MiB, the child's reads, the parent's re-reads, munmap |

[Tenant memory on Linux's page tables](../../../book/src/design/tenant-memory-on-linux-page-tables.md)
explains the services, page tables, faults and address-space adoption.
[What vOSTD adds on top](../../../book/src/design/what-vostd-adds-on-top.md)
explains the walk, copies, frame references, the range lock, permission changes,
the retire list and the sleeping contract.
[What it costs](../../../book/src/design/what-it-costs.md#memory) gives the numbers.

## Files

| file | what it is |
|---|---|
| `src/lib.rs` | the kernel proper: a pinned FIFO scheduler, the tenant driver, and every scenario |
| `mem.S` | the tenant program: a command loop (touch, write, check, spin, read one, write one, and count, the rewind check's count kept in a register and in memory), timed per page with `rdtsc` |
| `Cargo.toml` | the crate |
