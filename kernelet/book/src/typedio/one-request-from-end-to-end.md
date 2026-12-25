# One request from end to end

A TypedIO frontend submits a Rust value describing an operation. The image half retains its local storage; the host half validates the transfer, retains Linux pages, and dispatches the backend. The backend implements device policy through Linux adapters. This overview follows a 4 KiB block read from an Asterinas block-I/O request (BIO).

## The frontend submits a request

At boot, `asterinas/typedio/block.rs` discovers `BlockProtocol` attachments, opens one queue per disk, and registers devices beginning with `/dev/vda`. Discovery checks the configuration, request, and reply type digests before exposing the immutable configuration. Opening reserves request credits, buffer slots, and result storage. A request credit remains occupied until its completion is consumed.

<div class="background">

**Asterinas: BIO storage.** A BIO groups an operation, sector range, and buffer segments. `SubmittedBio` retains the submitted request until the driver calls `complete`. Each segment exposes a slice of `DmaBuffer<FromAndToDevice>`, which may own a direct DMA stream or a suballocation from a pool or arena. Retaining the BIO keeps those suballocations unavailable for reuse.

</div>

The frontend validates the request’s size, alignment, capacity, and access policy. It submits inline from `enqueue` when the caller is outside atomic context, no earlier BIO is staged or being submitted, and a pending slot is free. Otherwise it stages the BIO for a submission worker. The stage is unbounded because BIO callers treat refusal as an I/O error rather than backpressure; a bounded stage caused `fsync` to fail with `EBUSY`. A BIO never overtakes an earlier accepted BIO. In particular, a flush stays behind every write accepted before it.

For each BIO slice, `DmaBuffer::retained_range` composes the slice and pool offsets and returns covering untyped frames plus a relative byte range. `KletBuf::from_owned_segment` consumes that retained range without another frame clone. A read carries `KletBuf<Writable>`: `Writable` permits host writes, not exclusive ownership of the bytes. vOSTD’s DMA storage is implemented over `USegment`, a segment of reference-counted untyped frames; this preparation does not map a physical device.

*Simplified from `asterinas/typedio/block.rs` (`request`). Buffer construction and error handling are omitted.*

```rust
let sector = Sector(
    bio.sid_range()
        .start
        .to_raw()
        .checked_add(bio.sid_offset())
        .ok_or(TransferError::Invalid)?,
);
BlockRequest::Read {
    sector,
    buffers: buffers(bio)?,
}
```

The frontend installs the BIO in its pending table before calling `Queue::try_submit`, because completion can arrive before submission returns. Encoding borrows the request, reserves image slots holding independent frame references, and forms a bounded wire record. One `SUBMIT` service captures that record. Rejection rolls back both halves and returns the original request; temporary pressure restores the BIO at the head of staging. Acceptance lets the image drop the original message while pending slots retain its frames. The service may sleep during submission but does not wait for I/O completion.

## The backend performs the request

The host backend is safe Rust linked into the C endovisor module. A factory constructs it from the holder’s attachment before startup. The backend receives a reconstructed `BlockRequest`, never an image-local Rust object.

Inside `SUBMIT`, the framework copies metadata into a private, preallocated snapshot. It checks the queue, tag, completion credit, and each buffer’s length, access, slot, and page span. The C pin helper rejects metadata pages, holes, and transitional grant entries. Under `grant_lock`, it resolves the covered pages and acquires Linux references before reclaim can remove the grant’s last reference. Partial failure releases provisional references without publishing buffer returns.

Acceptance commits the leases before `Backend::handle` runs inline on the submitting carrier, the Linux task running the vCPU. An admission gate permits one handler per queue; concurrent contenders receive `EAGAIN` and a later capacity notification. No framework lock spans the handler. Backend validation separately checks the disk extent, alignment, read-only restriction, and operation support.

For a file-backed disk, `BlockTarget::read` prepares an owned I/O record, page vectors, worker continuation, and completion policy. The safe sequencer starts the record when preceding barriers permit it. The C adapter presents the leased pages through a Linux file iterator. Eligible direct I/O starts with `IOCB_NOWAIT`; buffered I/O, requests needing block-layer splitting, flushes, and retries that cannot proceed immediately run on reserved workers. The [block backend](backend-framework.md#example-a-block-backend) explains the submission/callback handoff.

Host access uses the retained Linux pages, never a fresh lookup through the original grant address. Ballooning or sandbox teardown can remove that address without invalidating the lease. After Linux access ends, the adapter drops every buffer before invoking the completion policy. Each drop releases Linux references and publishes a slot-number return. The policy then publishes the tagged `BlockReply`.

Block requires access to end before every completion, including errors. This permits the frontend to complete the BIO and release its pool suballocations. Generic TypedIO allows a backend to retain a buffer beyond its reply; that behavior does not satisfy the Block contract. The framework has no general completion gate that enforces this stronger ordering.

## The reply wakes the frontend

The host knows the request tag, not the frontend’s sleeping task. Notification and wakeup proceed as follows:

1. The host publishes a completion or buffer return and latches the queue’s event bits. If armed, it sets the bound line’s bit in the sandbox’s shared 256-line record and raises `KLET_VIRQ_LINES` on the last binding/rearming vCPU, with an online-carrier fallback.
2. vOSTD claims pending bits while retaining the corresponding line owners, then invokes their `IrqLine` callbacks in interrupt context. Device lines do not request preemption. Only `KICK` makes that unconditional request; a callback that wakes a task goes through the scheduler’s own preemption decision.
3. The block callback serializes drains, consumes up to 64 completions, releases returned frame references, and finds BIOs by tag. For reads it validates `sync_from_device`, then calls `SubmittedBio::complete`; interrupt-context completion queues the BIO’s preallocated block-softirq node. The submission worker handles staged BIOs, not completion draining.
4. The callback acknowledges causes and rearms atomically with the host’s record check. Remaining work or a callback that contended for the drain lock raises a local continuation. It also wakes the submission worker when staged work can retry. A capacity-change flag catches progress while a submitter temporarily owns the staged head outside the lock.

`LINES` is a coalesced summary interrupt. Pending line identities and per-source causes preserve work across coalescing; neither is a result count. The [interrupt chapter](interrupts.md) explains notification ownership. Removing unconditional preemption avoided switching the sole runnable task to idle until the next timer tick; the measured effect is recorded in [Performance results](performance-results.md).

For coherent grant RAM, DMA synchronization performs range validation without cache maintenance. Completion still establishes that host access ended. A return record can be processed after the associated reply: the reply proves host quiescence, while the return restores local buffer-slot capacity.

Dropping a queue does not revoke accepted work. The image registry retains it and drains closed queues from device interrupts and timer ticks until `RETIRE_QUEUE` succeeds. Sandbox death disables host delivery and abandons image ownership; host leases survive independently, without delaying grant teardown.

## Architecture

The frontend and backend decide device policy. The trusted core halves, vOSTD, and C adapters establish transfer, storage lifetime, and notification contracts.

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

The trusted computing base includes both core halves, vOSTD, the derive macro, the endovisor’s loader and C adapters, and Linux. Safe backend code moves owned resources through those APIs; it does not manipulate Linux page references. Safe Rust alone does not establish device ordering, progress, or the still-incomplete [cross-kernel byte-access contract](kernelet-buffers.md#synchronization-and-host-access).
