# One request from end to end

A TypedIO frontend submits a Rust value describing an operation. The image half of the framework and vOSTD retain its local storage; the host half validates transfer, retains Linux pages and dispatches the backend. The backend implements device policy through Linux adapters. This overview follows a 4 KiB block read.

## The frontend submits a request

*Proposed frontend example. `buffer` is a bidirectional `DmaStream` containing at least 4 KiB, and `sector` is a valid block-protocol sector. Device selection, the pending table and `wait_reply` belong to the frontend.*

```rust
let devices = discover::<BlockProtocol>()?;
let device = select_device(&devices)?;
let queue = device.open_queue(options)?;
let frontend = BlockFrontend::new(queue)?;

let destination = KletBuf::<Writable>::new(&buffer, 0..4096)?;
let pending = frontend.submit(BlockRequest::Read {
    sector,
    buffers: [destination].try_into()?,
})?;
let reply = wait_reply(pending)?;
```

`BlockProtocol` names configuration, request and reply types shared by both builds. Discovery checks their definition digests and obtains the immutable configuration constructed by the backend when the holder attached the disk. Opening the queue reserves request credits, buffer slots and result storage. Frontend initialization also installs the completion worker and IRQ binding needed by `wait_reply`.

<div class="background">

**OSTD: DMA and BIOs.** A DMA object owns storage prepared for device access. Streaming DMA APIs include synchronization calls around transfers. An Asterinas block-I/O request (BIO) owns buffer segments, and `SubmittedBio` retains that request until the frontend completes it. The current segments expose `dma_slice()`, a `Slice<DmaBuffer<FromAndToDevice>>`, whose backing may be direct, pooled or arena storage.

</div>

vOSTD’s DMA module is currently a stub. TypedIO requires a grant-backed implementation over `USegment`, a set of references to untyped frames. In this profile the host accesses the same pages; preparation is not a physical-device DMA mapping. [`KletBuf`](kernelet-buffers.md) holds a clone of the frame references and the exact byte range. For a read, `Writable` authorizes host writes. It does not revoke the frontend’s other aliases.

The actual block frontend exports each BIO slice with its slice and pool offsets included. It retains the submitted BIO until completion to prevent the pool range from being reused. Independently, image-side pending frame references prevent freeing or retyping the frames while the host owns the buffer. The pool-export path is a required integration addition; the plain stream example does not imply that every current pool variant already exposes it.

Before calling `try_submit`, the frontend assigns a `u64` request tag and installs its pending entry. The framework encodes a borrowed request, reserves slots holding segment clones and performs one host call. Success transfers ownership to the host and drops the original request; rejection rolls back reservations and returns it intact. The tag entry is removed on rejection. The call may sleep in the backend’s submission work, but does not wait for the read to finish. `wait_reply` performs that wait in the frontend.

## The backend performs the request

The host backend is safe Rust linked into the C endovisor module. A factory constructs it from the holder’s attached file and parameters before startup. The backend receives a reconstructed `BlockRequest`; it never reads an image-local Rust object.

Inside `SUBMIT`, the framework first copies the wire metadata into a private snapshot and validates its fields. For each buffer, it checks the slot, length arithmetic, data-page bounds and page count. An address inside the grant’s maximum reservation is insufficient: metadata, holes and transitional pages are rejected. The pin helper resolves each page through the instance’s private records and acquires Linux page references while synchronized against reclaim and teardown.

Only then does the host commit acceptance and call `Backend::handle` inline on the submitting carrier’s Linux stack, with no framework lock held. The framework validates transfer structure and instance authority. The backend separately checks sector ranges, alignment, operation permissions and read-only policy.

*Proposed read dispatch, after the block sequencer has made this request eligible. `target` is a trusted file-I/O adapter. It owns the buffers until Linux access ends, drops them, and then invokes the closure.*

```rust
let (message, completer) = request.into_parts();
if let BlockRequest::Read { sector, buffers } = message {
    target.read(sector, buffers, move |status| {
        completer.finish(BlockReply { status });
    });
}
```

The **completer** is the single right to finish an accepted request. The adapter retains it for the result callback and retains the buffers for Linux access. It constructs page vectors from the leased Linux pages and invokes the file operation, deferring a blocking operation to a worker. The full [block backend](backend-framework.md#example-a-block-backend) also orders flushes relative to writes.

Host copies and Linux adapters use the retained pages, never the original grant addresses after acceptance. Ballooning or sandbox teardown can remove those addresses without invalidating the lease. Returning a buffer drops its Linux references and publishes a slot-number return record. Host code never invokes an image allocator or destructor. The image later drops its own pending segment when processing the return.

For Block, the adapter ends all access and drops its buffers before finishing the request, including on I/O failure. The frontend can then complete the BIO without allowing later pool reuse to race that I/O. Generic TypedIO permits a backend to keep a buffer after its reply; that behavior would violate the block protocol even though the page lease still prevents physical-page freeing.

## The reply wakes the frontend

The host knows the request tag, not the frontend’s sleeping task. Notification and wakeup proceed as follows:

1. The host publishes the tagged completion, latches the source’s event flags and sets the bound line in the instance’s pending-line bitmap before raising `KLET_VIRQ_LINES`. The target is the vCPU that last bound or rearmed the source, with an online-vCPU fallback.
2. The proposed vOSTD line dispatcher exchanges the four bitmap words with zero and invokes registered `IrqLine` callbacks through its IRQ entry path. The line callback schedules the frontend’s worker. Current vOSTD treats `VIRQ_LINES` as a rescheduling signal; the line dispatcher and OSTD-compatible `IrqLine` API are required additions.
3. The worker takes event flags, drains bounded batches of buffer returns even if no reply exists, dispatches completions by tag and wakes their waiters. It retries draining until rearming succeeds. If its service budget expires first, it schedules continued service without losing pending work.

`LINES` is a coalesced summary interrupt, not a separate bit for every queue. Pending line identities and per-source event flags preserve work across coalescing. [Interrupt delivery](interrupts.md) specifies the drain/rearm handshake that prevents later completions from being stranded.

After a successful read, the frontend performs `sync_from_device` before consuming the bytes. For the initial coherent grant profile this requires no cache maintenance; observing completion still establishes that the block adapter ended its access. A returned buffer’s pending frame references can be released later than its reply is consumed.

Abandoning a waiter does not release accepted work. Closing a queue transfers occupied slots to image-half cleanup driven by vOSTD’s IRQ path. Death abandons image ownership and detaches notifications; host page leases survive independently, and sandbox teardown does not wait for them.

## Architecture

The frontend and backend decide device policy. The trusted core halves, vOSTD and C adapters establish transfer, storage lifetime and notification contracts.

*Proposed layers. Both builds compile the protocol definitions; Rust owners remain local to their build.*

```mermaid
flowchart TB
    A["Application I/O"] --> F["Safe Asterinas frontend"]
    F --> I["TypedIO image half and vOSTD"]
    I -->|"One service: capture, decode, accept"| H["TypedIO host half"]
    H -->|"Inline on the carrier"| B["Safe backend"]
    B --> L["Trusted C adapters and Linux"]
    L -->|"Buffer returns and completion"| H
    H -->|"Pending lines and virtual interrupt"| I
```

The trusted computing base includes both core halves, vOSTD, the derive macro, the endovisor’s loader and C adapters, and Linux. A safe backend chooses how long to own a buffer, but does not manually retain pages or prove when Linux I/O has stopped accessing them; the adapter and framework establish those conditions. Safe Rust alone does not prove device policy, data ordering or progress.
