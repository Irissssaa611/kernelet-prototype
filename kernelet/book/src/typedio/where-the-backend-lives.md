# Where the backend lives

A frontend lives in the kernelet image, as part of the kernel proper. Its backend could live in either of two places:

- **In the host kernel**, as part of the endovisor module. The backend is then built separately from its frontend. vhost takes this approach: a vhost backend runs in the host kernel, apart from the guest’s driver.
- **In the kernelet image**, compiled and linked with its frontend. The backend’s code would still run on a Linux task, with its own stack and heap, but it would ship in the same image as the frontend. This option is attractive because one compilation would cover both halves, so they would agree on every message type with no further machinery.

TypedIO places the backend in the host kernel. This section explains why, states what that choice costs, and shows how the design pays the cost.

## Why the host kernel and not the image

**A backend needs Linux.** A block backend submits block I/O, and a Vsock or filesystem backend uses Linux’s file and network stacks. Code in a kernel module can call the functions that Linux exports. Code in a kernelet image cannot: the image imports no host symbols and reaches Linux only through its service table, as [The kernelet ABI](../design/the-kernelet-abi.md) describes. A backend in the image would need a new C service in the endovisor for every Linux function that it uses.

**Some backends serve several parties.** A Vsock backend routes between kernelets, and between a kernelet and host applications. Every party must trust it, so it can belong to none of their images.

**A backend holds authority.** It enforces what the holder authorized, such as a disk range or a set of Vsock peers. Those checks must not run inside the kernelet that they constrain.

**Kernelet code stays on carriers.** With the backend in the host, no code from an image runs on other Linux tasks, so the rules for [stopping a kernelet](../design/stopping-a-kernelet.md) and reclaiming its resources need no extension.

## What separate builds cost, and how the design pays

The image placement has one real advantage, noted above: a single compilation would make agreement on message types automatic. With the backend in the host, the two halves are built separately, and the design must establish that agreement itself.

| Shortcoming of separate builds | How the design addresses it |
|---|---|
| **Rust has no stable ABI.** The compiler chooses the layout of an ordinary struct or enum, and two builds need not choose alike. One build cannot read a `BlockRequest` or an `Arc<DmaStream>` that the other wrote. | No value in a Rust-chosen layout crosses the boundary. Each message type has a **wire form**, a C-layout type that the derive macro generates from it. See [Transfer representation](protocols-and-messages.md#transfer-representation). |
| **A protocol can name only types that both builds have.** vOSTD’s types, such as `DmaStream`, do not exist in the host, so the host could not compile a request that names one. | Everything that a message may contain is defined in the [TypedIO core crate](protocols-and-messages.md), which both builds compile. A buffer travels as a [`KletBuf`](kernelet-buffers.md), a type of that crate. |
| **Neither side can free the other’s objects.** The backend cannot drop an `Arc` that lives in the kernelet’s heap, yet only the backend knows when it has finished with a buffer. | The backend owns each buffer that it receives and returns it by dropping it, and release takes two steps, one on each side. The drop releases the host’s own record, in host memory, and queues a return record for the kernelet. vOSTD then releases the kernelet’s reference, inside the kernelet, when the frontend next services the queue. See [The life of a buffer](kernelet-buffers.md#the-life-of-a-buffer). |
| **The two builds can drift apart.** If the image and the host were built from different definitions of a message, each would misread the other’s bytes. | Both builds compile one shared protocol crate, and the operator builds the host module and every image from one revision. Each side also computes a **type digest** from its definitions, and [discovery](discovery-and-configuration.md) binds a device only when the digests are equal. A stale pair fails at discovery instead of misreading memory. |
| **A frontend and its backend cannot yet evolve independently.** Independent evolution could become useful, for example to update the host without rebuilding every image. | It is not a goal of the initial design. Because equal digests are required, a protocol changes in the shared crate and takes effect when both sides are rebuilt, so a protocol carries no compatibility burden for now. The design leaves the door open: frontends and backends never see the wire form, so a later revision can replace digest equality with a compatibility rule, such as a backend that accepts several versions of a wire form, without changing their APIs. |
| **Generated code joins the TCB.** The derive macro produces the wire forms and the conversions to and from them. | The conversions assign the fields of one Rust type to another, so they are ordinary safe Rust. Only the resource hooks and the one bounded copy across the boundary use `unsafe`, and vOSTD and the host framework supply those. |
