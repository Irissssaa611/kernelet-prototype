# Alternatives and related work

The alternatives below are judged against the [design goals](README.md#design-goals-and-requirements): safe integration, bounded resources, a reviewable trusted boundary, and measurable performance.

| Alternative | Tradeoff and initial choice |
|---|---|
| Per-device host services only | Simple for a console, but each new device must repeat transfer and lifetime rules; TypedIO shares those mechanisms |
| Arbitrary native Rust objects | Couples layouts, allocators, destructors, and module lifetimes; admit only checked message types and explicit resources |
| A general byte codec | Useful across different layouts; the initial matching builds use fixed-layout wire forms with field conversion, validation, resource resolution, and metadata copying |
| Independent host/image evolution | Requires a compatibility policy beyond type digests; the prototype rebuilds both sides and host tools from the same revision |
| Exclusive payload ownership | Can guarantee immutable inputs, but does not fit existing mapped or cloned BIO storage; `KletBuf` retains a shared byte range |
| Request-scoped buffers only | Viable for Block and simpler to retire, but excludes independent buffer lifetimes; the common design keeps separate return records |
| VirtIO transport | Supplies an established device protocol; TypedIO instead derives message transfers and uses shared stream pipes for Vsock |
| Lock-free shared metadata | Could reduce service calls, but adds index-validation and access-withdrawal obligations; the initial design uses host locks |
| Copy all block payloads | Could isolate Linux’s accesses from shared guest bytes at a bandwidth cost; the selected file adapter passes leased pages, subject to an access audit |
| Runtime device replacement | Requires discovery changes and removal semantics; initial attachments are fixed before startup |

Request-scoped retention is a real alternative for the first Block backend: an outstanding-I/O owner can keep all buffers until completion. Vsock uses host-owned pipes for payload and does not demonstrate a need for post-reply kernelet buffers. The chosen common API nevertheless separates completion and return so a backend may retain buffers independently. That choice costs buffer slots, a return channel, notifications, and closed-queue cleanup. Block imposes return-before-reply as a backend contract; [framework enforcement](open-questions.md#observing-or-demanding-buffer-return) remains open.

The selected Block adapter uses a retained Linux file and page-vector iterators. Worker execution handles blocking targets, but does not make their CPU accesses compatible with shared guest bytes. A copying comparison is useful for measurement and may become necessary for unsupported targets. It is not a specified fallback today; adopting one requires a byte-copy contract, initialized read storage, valid copy-back extents, and completion after copy-back. Direct access is an optimization to validate, not evidence that arbitrary target stacks are safe.

[RedLeaf (OSDI 2020)](https://www.usenix.org/conference/osdi20/presentation/narayanan-vikram) uses tracked shared-heap references, `RRef<T>`, to transfer ownership between language-isolated domains. TypedIO similarly admits a restricted set of transferable types and tracks resource ownership. Its buffers refer to existing untyped DMA storage rather than general shared-heap objects. The initial message set excludes raw pointers, and no cross-domain Rust trait call forms part of the image ABI. Mutable payloads may change through existing aliases, so TypedIO does not promise unchanged inputs for retry.

[Theseus (OSDI 2020)](https://www.usenix.org/conference/osdi20/presentation/boos) uses language-level ownership to reduce hidden dependencies between kernel components. Its cleanup and recovery mechanisms must be distinguished from kernelet eviction, which can abandon guest destructors. TypedIO therefore retains host-owned lifetime records independently of the guest stack and heap.

[Tock (SOSP 2017)](https://tockos.org/assets/papers/tock-sosp2017.pdf), §4, scopes access to per-process grant storage so references cannot escape the access operation. TypedIO deliberately allows host access after `handle` returns. Tock’s grant is per-process kernel state; a kernelet’s grant is a reserved address range whose data pages can be added or reclaimed individually. The shared name does not imply the same lifetime mechanism.

[State spill (EuroSys 2017)](https://www.yecl.org/publications/boos2017eurosys.pdf) examines state retained across component boundaries. Moving device policy into safe backends does not remove TypedIO’s outstanding callbacks or shared state. Queue depth, buffer slots, pages per slot, attachment limits, and pipe capacity bound its request records, page lists, returns, bindings, and adapter allocations. Those bounds must include records retained after queue closure or instance death; they do not establish a small trusted-code size by themselves.
