# Why a kernel of your own

A cloud provider, the **operator** of its machines, must keep its customers, called **tenants**, from reading or corrupting each other's data, or starving each other of the machine. The business is profitable only because one physical computer runs programs from many tenants. Tenants do not trust each other, and the operator trusts none of them.

There are two established ways to keep them apart. This chapter introduces a third.

## Two ways to share a machine

A **virtual machine** separates tenants strongly, at the price of a second layer of everything. It gives each tenant a whole simulated computer, in which the tenant installs a kernel and runs programs on that kernel. A layer underneath, the *hypervisor*, shares the real machine among the simulated ones. The separation is the hardware's own: the processor refuses to let a guest touch anything outside its simulated machine. The second layer is a second kernel per tenant, a second translation of every memory address (once through the guest's page table, once through the hypervisor's), and a trap into the hypervisor whenever a guest touches a device the hypervisor simulates.

A **container** costs almost nothing, but separates tenants only as deeply as the shared kernel is correct. It gives each tenant a slice of one kernel; what separates tenants is bookkeeping inside it, which hides one tenant's processes and files from another's. There is one kernel and one translation of every address, which is why it is cheap. But every tenant can call nearly every system call of the shared kernel, in practice Linux, which is built from tens of millions of lines of C, and a bug anywhere in that surface is a hole between tenants.

```mermaid
flowchart LR
    subgraph KL["Kernelets"]
        direction TB
        b3["tenant B's<br/>programs"] --> bkl
        a3["tenant A's<br/>programs"] --> akl
        subgraph hk["the host kernel"]
            direction TB
            bkl["tenant B's<br/>kernelet"] --> endo["the endovisor"]
            akl["tenant A's<br/>kernelet"] --> endo
        end
        endo --> hw3[hardware]
    end
    subgraph CT["Containers"]
        direction TB
        a2["tenant A's<br/>programs"] --> sk["one shared<br/>kernel"]
        b2["tenant B's<br/>programs"] --> sk
        sk --> hw2[hardware]
    end
    subgraph VM["Virtual machines"]
        direction TB
        a1["tenant A's<br/>programs"] --> ak["tenant A's<br/>kernel"]
        b1["tenant B's<br/>programs"] --> bk["tenant B's<br/>kernel"]
        ak --> hv[hypervisor]
        bk --> hv
        hv --> hw1[hardware]
    end
    VM ~~~ CT ~~~ KL
```

In each panel an arrow points from code to the layer that serves its requests; a kernelet's requests go to the endovisor, introduced below.

## A kernel inside the kernel

The third panel is the **kernelet**: a tenant's own kernel, loaded *into* the kernel that runs the machine, the **host kernel**, and run there in kernel mode beside the host's own code. Each tenant gets a kernel of its own, as with a virtual machine, but with no hypervisor and no simulated hardware: a kernelet is an ordinary piece of code that the host loads into its own memory.

A component of the host kernel, the **endovisor**, creates, serves and destroys kernelets, as a hypervisor does its guests, but from inside the host rather than beneath it.

A kernel of its own means one that no other tenant shares, not one the tenant wrote. The operator, not the tenant, compiles every kernelet. Code in kernel mode can do anything: read any memory, write any page table, halt the machine. Loading a binary a tenant supplied would hand the tenant the whole computer. So the operator builds each kernelet from source, with a compiler the operator trusts, and offers tenants a choice among those kernels.

A kernelet must keep even its own bugs inside its tenant. Compiling the kernelet does not make it correct, and the tenant's programs are hostile. A kernelet has two layers, described in the next section: a large one, the *kernel proper*, which implements the system calls the tenant's programs make and certainly has bugs, and a small one underneath it. What has to hold is that even a kernel proper that a tenant's program has taken over through such a bug cannot touch anything outside its own tenant: a bug in a kernelet should hurt only the tenant it serves. The next two sections show why the way a kernelet's source is written makes that true.

## A kernel in two layers

A kernelet's source is written the way Asterinas is: as a *framekernel*, split into two layers with a hard rule between them. Asterinas is a Rust kernel that aims to run the programs Linux runs.

- **OSTD**, the *framework*, is the small part of the kernel that may use Rust's `unsafe`. It wraps the machine (page tables, tasks, interrupts, entry to user mode) in an interface that cannot be misused to corrupt memory.
- **The kernel proper** is everything else: system calls, file systems, the network stack, process and memory management. It is written entirely in *safe* Rust against OSTD's interface, in every one of its crates.

So the kernel proper can reach the machine only through OSTD's interface. It cannot read through a forged address, because safe Rust cannot dereference one. It cannot execute a privileged instruction, because that takes inline assembly, which is `unsafe`. It can change a page table only by asking OSTD, which checks every request before carrying it out.

The libraries the kernel proper uses must not give it a way around OSTD either. Every crate from outside the kernel proper must offer no safe function that does what only `unsafe` code should, such as running a privileged instruction or handing the hardware an unchecked physical address. Rust's `core`, `alloc` and `compiler_builtins` are the exception: they contain `unsafe` code that every Rust program trusts.

Asterinas's own kernel proper does not yet keep that rule in every crate it links. Its default build pulls in a confidential-computing crate whose safe functions hand the hardware an unchecked physical address, which Asterinas's own source marks as a fault to fix, and a processor-support crate whose safe functions run privileged instructions. A kernelet build must leave both out.

This book's kernels link nothing beyond `core`, `alloc`, `compiler_builtins`, one small helper crate shared with OSTD, and vOSTD.

The kernel proper's confinement to OSTD's interface rests on a property of OSTD called **soundness**: no safe Rust code written against its interface can break memory safety, whatever that code does. Soundness is the foundation of kernelets, as the next section shows.

OSTD's soundness is argued, not proved. Its authors lay out the argument in a written soundness analysis and rely on review; research on Asterinas adds fuzzing, model checking and a verified memory-management design.

## The same kernel, a different framework

Now give the kernel proper a *different* OSTD, one that confines every request it passes to the host to one tenant's resources. It keeps the same interface, so the kernel proper needs no change at all. Underneath, most operations that would touch hardware become requests to the host, and the few that are harmless to it, such as reading the cycle counter, the framework still does itself. The book calls that framework **vOSTD**, *virtual OSTD*, as a virtual machine is a virtual computer. The kernel proper is linked with vOSTD into one image, which is what runs as a kernelet.

Whether a kernelet can corrupt the host, and through it another tenant, then comes down to four things being right: vOSTD, which is new code that uses `unsafe` as OSTD does; the `unsafe` code inside `core`, `alloc` and the library crates; the compiler; and the host's handling of each request. OSTD's soundness analysis does not carry over to vOSTD, so the chapters that build vOSTD argue its soundness piece by piece.

That covers corruption, and reads the program asks for. Side channels, by which code learns what it may not read through timing or speculative execution, are not stopped by the language; this book treats them as out of scope.

A kernel proper can call only code linked into its image, including vOSTD and its Rust libraries. At startup the host gives vOSTD a fixed list of functions it may call, the **service table**. The host also grants access to specific memory. This includes the boot arguments, the sandbox's RAM and its page descriptors, buffers returned by services, a shared record for each virtual CPU and tenant address space, and the tenant's page tables. vOSTD can read those tables and copy tenant data through the host's mapping of RAM. The [kernelet ABI](../design/the-kernelet-abi.md#the-grant-and-the-direct-map) explains how vOSTD identifies the pages it may access.

Safe Rust allows a kernelet to loop forever. Keeping it from starving its neighbors is the host's job.
The [carrier scheduling contract](../endovisor/carrier-scheduling.md) gives Linux a scheduling point
before it resumes guest kernel code, even if the guest holds a preemption guard or masks virtual interrupts.

## What the book builds

The host in this book is **Linux**. The project builds Linux 6.16 for x86-64 with the carrier hooks enabled and loads the endovisor as a kernel module. The build disables vsyscall emulation, which would otherwise let a tenant have Linux run a system call the endovisor never sees. The teaching setup uses four-level page tables and disables kernel indirect branch tracking and user protection keys.

The book runs five small teaching kernels as kernelets inside that Linux. Through them it exercises the hardest parts of OSTD's interface with the real Linux mechanisms. The first is a teaching example from the Asterinas project, run **with its source unchanged**: a kernel of about a hundred lines of safe Rust that runs one user program and serves its two system calls, `write` and `exit`. The other four, written for Kernelet, exercise what the hundred lines do not reach: a scheduler of the kernelet's own, the host taking a processor back from kernel code, exceptions and being stopped, and a tenant address space under load. A sixth kernel tests the PIE image format by running concurrent instances with shared code and private state.

The holder chooses an initial size (`memory_initial`) and a maximum (`memory_max`) for the sandbox's **grant** of RAM. The endovisor rounds both up to multiples of 2 MiB, up to 4 GiB. Linux backs the initial grant at startup. As demand changes, the sandbox can grow to the maximum or return free pages to Linux.

The grant holds the sandbox's page metadata, kernel heap and tenant data pages. The kernel image has its own mapping. Sandboxes of the same kind can run concurrently, sharing physical code pages while keeping their writable data private. The tests exercise this separation without proving isolation against every possible kernel bug. Device attachment remains unsupported.

The teaching kernels and the Asterinas kernel use the same OSDK frame and heap allocators with vOSTD. The memory test kernel also uses a small instrumentation module to read counters and slow one service down.

## The words

These are used in one sense throughout the book.

| word | meaning |
|---|---|
| **tenant** | whoever's programs run in a sandbox; assumed hostile |
| **operator** | whoever runs the machine: builds the kernelets, configures the host, and is trusted |
| **kernelet** | one instance of a kernel proper written in safe Rust against OSTD's interface (in principle Asterinas's full kernel proper; in this book, a hundred-line example kernel from the Asterinas project and four small test kernels), linked with vOSTD and running in kernel mode inside the host kernel |
| **sandbox** | one tenant's environment: a kernelet plus the user-mode programs it serves. What a virtual machine or a container is to its tenant |
| **host kernel**, or **host** | the kernel that owns the machine. In this book, Linux |
| **endovisor** | the component of the host kernel that creates, serves and destroys kernelets. *Endo-* because it sits inside the host kernel, beside the kernelets, where a hypervisor sits beneath its guests. In this book, a Linux kernel module |
| **vOSTD** | the framework inside a kernelet: OSTD's interface with a different implementation underneath |
| **service table** | the fixed list of host functions vOSTD may call; its only way to call the host |
| **grant** | a sandbox's RAM for page metadata, heap and frame allocations, with a fixed maximum and variable host backing |
| **[virtual CPU](../design/tasks-and-virtual-cpus.md)** | one of the fixed number of processors a kernelet is given when it is created; the kernelet schedules its tasks on them as a kernel does on real processors |
| **[carrier](../design/carriers.md)** | a Linux task (Linux's word for a thread) that carries one of a kernelet's virtual CPUs: Linux schedules the task, and the kernelet runs its own code and the tenant's programs on it |
| **[kernelet runtime](../design/the-endovisor-uapi.md#the-holder-runtime)** | the host program that creates and configures sandboxes, as a container runtime does |
| **[carrier event hooks](../design/carrier-hooks.md)** | the two functions Linux calls for a carrier, at a system call and on the way back to user mode, which is where a carrier enters and leaves kernelet code; the core of the one small patch to Linux |

<div class="recap">

**Recap.** A kernelet is a tenant's own kernel: a kernel proper in safe Rust, compiled by the operator, over a framework, vOSTD, that offers the same interface as the real framework but confines every request to the tenant's own resources. A bug in it should hurt only the tenant it serves. It reaches the host only through the service table and the memory the host hands it, and the host's timer, not the language, keeps it from holding a processor. Linux is the host in this book; the endovisor is the Linux module that serves kernelets.

</div>
