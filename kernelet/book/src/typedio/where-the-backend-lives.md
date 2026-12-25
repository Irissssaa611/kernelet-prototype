# Where the backend lives

The frontend runs in the kernelet image, as part of the kernel proper. TypedIO places its backend in the host kernel, linked into the endovisor module. Both compile the same protocol definitions, but they own separate Rust objects and use separate allocators.

An alternative would compile the backend into the image and run it on Linux tasks with a separate stack and heap. One compilation would then cover both drivers. That benefit does not justify extending image execution and ownership beyond carriers.

## Why the host kernel and not the image

**A backend needs Linux.** The image imports no Linux symbols; it reaches the host through the [service table](../design/the-kernelet-abi.md). An image-resident backend would need host-service wrappers for the Linux operations it requires. A host backend instead uses trusted C shims for those operations.

**Some backends serve several parties.** The Vsock backend routes between kernelets and host applications. Its routing state and pipe storage must survive the departure of any one participant, so they belong to the host.

**A backend holds authority.** The holder authorizes a resource when attaching a device. Host code retains that resource and enforces its access restrictions independently of the kernelet that uses it.

**Image execution stays on carriers.** A carrier is the Linux task running a kernelet virtual CPU. The existing [eviction mechanism](../design/stopping-a-kernelet.md) needs no new image execution context. Teardown detaches TypedIO notifications before releasing grant pages. Host work retains its own references to pages still in use. Sandbox teardown does not wait for those leases.

## What separate builds cost, and how the design pays

The core crate, `typed_io`, has two Cargo features, `image` and `host`. Exactly one is enabled in a real build. The image half depends on vOSTD and owns image-side queues, transfer contexts and pending frame references. The host half owns host queues, page leases and backend dispatch. Both halves are trusted code. vOSTD supplies DMA storage, host-service entry and IRQ delivery without depending on the higher-level protocol crates; image-half cleanup registers with its interrupt path.

The common part defines `Message`, `Protocol`, supported leaf types and bounded containers. Protocol crates compose those types into device messages and forward the selected feature. Protocols and backends use `#![forbid(unsafe_code)]`; Asterinas frontends remain subject to its prohibition on unsafe code. The derive macro and resource hooks join the trusted computing base because they establish the transfer contract.

Rust gives ordinary objects no stable layout across builds. A message therefore crosses as a derived **wire form**: a padding-free, alignment-one record containing little-endian scalar bytes and resource descriptors. Separate C-layout service records carry queue options and completion batches. The receiver validates a private snapshot and reconstructs its own Rust value. [Encoding and decoding](protocols-and-messages.md#transfer-representation) form a transaction: rejection releases provisional reservations and leaves the sender’s value intact. No image-local owner, allocator or destructor crosses the ABI.

The host half is built as a freestanding Rust static library and linked as a prebuilt object into the C endovisor module. It does not use Linux’s Rust build support. C-callable entry points dispatch services into Rust; Rust reaches Linux allocation, locks, work queues and I/O through C shims. [Backend framework](backend-framework.md#building-the-host-half) gives the build and ownership boundary.

Matching builds are required. Discovery compares the configuration, request and reply type digests and rejects a detected mismatch before decoding configuration. Digests describe names, fields and wire layouts; they do not prove compatibility of resource hooks, generated transfer code or device semantics. The operator must rebuild the endovisor, host tools and images from the same revision. The shared `KLET_VERSION` remains `0` during prototyping, so equality of that version alone proves nothing about compatibility. Independent protocol evolution requires a separately defined compatibility policy.

**Current limitation.** Host placement centralizes Vsock routing and lifetime ownership, but also centralizes socket lookup. Every host read, write, and readiness request looks up its socket under the router’s global mutex before taking a connection reference. Payload copies then use independent direction locks. Multi-connection scaling of this lookup remains an [accounting and concurrency question](open-questions.md#accounting-and-deferred-cleanup).
