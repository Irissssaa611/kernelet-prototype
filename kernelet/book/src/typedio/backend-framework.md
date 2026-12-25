# Backend framework

The host half of `typed_io` links into the endovisor module. It resolves attachments, captures and validates messages, retains pages, bounds accepted work, and publishes results. Safe Rust backends implement device policy using that framework and trusted C adapters to Linux.

## Registration and dispatch

Module initialization registers factories for file-backed Block, RAM disk, and Vsock. `KLET_ATTACH_DEVICE` invokes a factory before startup and stores its backend with an encoded immutable configuration. A failed factory publishes no attachment. [Discovery and configuration](discovery-and-configuration.md) describes the holder’s inputs and startup cutoff.

`Queue::try_submit` makes one service call. On the submitting **carrier**, the Linux task running a kernelet vCPU, the host captures and validates the wire form, pins resources, records acceptance, and invokes `Backend::handle` directly. The handler runs in Linux process context with no framework lock held. A per-queue admission gate rejects concurrent contenders with `EAGAIN`, preserving accepted handler order without holding a spin lock across backend execution.

Handlers can take sleeping locks and start asynchronous I/O, but must not wait for I/O completion, frontend progress, or another request. Submission therefore requires enabled virtual interrupts and no spin locks. The block frontend stages BIOs submitted from atomic context instead of calling this service there.

<div class="background">

**Linux: deferred work.** A work queue runs an operation later on a Linux worker task. This adds scheduling and queueing cost, but permits operations that may wait. A worker has its own scheduling identity; selecting an allocation accounting group does not automatically attribute its CPU time or all device I/O to the originating carrier.

</div>

`typed_io::host::defer` accepts a `FnOnce() + Send + 'static` closure and returns `Result<(), TransferError>`. Allocation or enqueue failure drops the unqueued closure in the caller. Successful work retains module code and the active memory-control-group scope through execution. This is a process-context API; it is not a guaranteed continuation from an interrupt callback. Block reserves its continuation before starting I/O instead.

Detachment clears routing and removes instance registry references after carriers stop. It closes queues, revokes guest endpoints, and calls `Backend::detached(caller)` for each attachment without framework locks. Backends synchronize this notice with callbacks and owned work. Queue closure alone does not call `detached`. It calls `Backend::cancelled`, as a successful `CANCEL` does, so that a backend that is holding requests can complete the ones that are now marked cancelled. That callback runs without framework locks and must be bounded, non-sleeping, and allocation-free; the Vsock router uses it to complete cancelled posted receives without waiting for traffic.

## The backend request handle

`AcceptedRequest<P>` owns the decoded message and its unique completion right. `Caller { instance, attachment }` identifies the authenticated submitter; neither field comes from the request payload. `RequestError` reports `Cancelled`, `BackendDropped`, or `Transfer`.

*Simplified from `typedio/core/src/host/registry.rs` (`Backend`) and `typedio/core/src/host/queue.rs` (`AcceptedRequest`, `Completer`). Private fields and method bodies are omitted.*

```rust
pub trait Backend<P: Protocol>: Send + Sync + 'static {
    fn handle(&self, request: AcceptedRequest<P>);
    fn cancelled(&self) {}
    fn detached(&self, _caller: Caller) {}
}
impl<P: Protocol> AcceptedRequest<P> {
    pub fn caller(&self) -> Caller;
    pub fn message(&self) -> &P::Request;
    pub fn is_cancelled(&self) -> bool;
    pub fn into_parts(self) -> (P::Request, Completer<P>);
    pub fn finish(self, reply: P::Reply);
    pub fn finish_error(self, error: RequestError);
}
impl<P: Protocol> Completer<P> {
    pub fn caller(&self) -> Caller;
    pub fn is_cancelled(&self) -> bool;
    pub fn finish(self, reply: P::Reply);
    pub fn finish_error(self, error: RequestError);
}
```

`message()` borrows the decoded value. `into_parts()` separates it from its completion right, letting an adapter retain buffers while a callback owns the completer. Finishing consumes that right, so it cannot publish twice. Finishing an unsplit request drops its message first; field drop order does the same on abandonment. Dropping an unfinished completer publishes `BackendDropped`, unless cancellation or closure overrides publication. Forgetting it retains its request credit.

Reply encoding uses reserved result storage. Endpoint registration can fail; the framework then rolls back registrations, resets affected pipes, drops the reply, and publishes `Transfer`. `finish` does not return a delivery error to backend policy. Provisional reply endpoints become usable only after successful output copying by `POP`. Completion and buffer-return paths use IRQ-safe locks and do not allocate or sleep.

**Current limitation.** Generic completion does not wait for separately owned buffers. Dropping a split completer can report `BackendDropped` while an adapter still owns a lease. Frame/page retention prevents freeing or retyping, but not later reuse of a pool suballocation after the frontend completes its BIO. The shipped Block adapter keeps its completion policy with its buffers and releases them first on every completion or preparation-failure path. The framework does not enforce this rule for an arbitrary backend; [return observation](open-questions.md#observing-or-demanding-buffer-return) remains open.

## Example: a memory-backed disk

`RamDisk::attachment` allocates zeroed storage, applies read-only policy, and exposes one Block queue. The disk uses a host `Mutex<Vec<u8>>`, a sleeping Linux mutex around private disk bytes. Inline process-context dispatch can take that mutex.

The handler validates the whole operation before copying: nonempty segment list, count, per-segment sector alignment, aggregate length, checked sector offset, and disk extent. Writes also check read-only policy. Reads copy disk bytes into `Writable` leases; writes copy from `Readable` leases into disk storage.

*Unchanged from `typedio/backends/src/ramdisk.rs` (`RamDisk::handle`).*

```rust
impl Backend<BlockProtocol> for RamDisk {
    fn handle(&self, request: AcceptedRequest<BlockProtocol>) {
        let status = self
            .execute(request.message())
            .err()
            .unwrap_or(BlockStatus::Success);
        request.finish(BlockReply { status });
    }
}
```

Because the handler keeps the request unsplit, `finish` returns its buffers before publishing the result. The sole queue’s admission gate serializes copies through handler return, so a flush encounters no preceding copy still running. The advertised flush succeeds as an ordering operation on volatile memory; it does not promise power-loss durability.

## Example: a block backend

The file backend combines a safe per-attachment sequencer with trusted `BlockTarget`, which retains the holder’s Linux file and credentials. Backend policy validates the operation, read-only restriction, sector range, segment count, and transfer length. The target separately validates page-vector offsets and alignment and prepares Linux I/O ownership.

Preparation and start are distinct. `BlockTarget::read` and `write` consume buffers and a `Completion` policy object and return a `PreparedIo`, or return the policy with `TargetStatus` after dropping all buffers. `flush` prepares a bufferless record. Preparation allocates the callback context, page vectors, and embedded worker continuation before the sequencer admits work. Allocation failure therefore completes with an error without decrementing an active-write count that was never incremented.

*Simplified from `typedio/core/src/host/block_target.rs` (`Completion`, `PreparedIo`). The `deferred` argument requires worker dispatch when starting from an interrupt callback.*

```rust
pub trait Completion: Send + 'static {
    fn is_cancelled(&self) -> bool;
    fn complete(self, status: TargetStatus);
}
impl PreparedIo {
    pub fn start(self, deferred: bool);
}
```

`PreparedIo` owns unstarted work. Starting transfers it to C exactly once; dropping it cancels unstarted work through the same completion path. The callback context retains buffers until all Linux access ends. The completion trampoline drops those buffers before calling the policy’s `complete` method. `TargetStatus` distinguishes success, I/O error, invalid request, read-only denial, unsupported operation, and no space. A short transfer is `IoError`, without rollback.

The sequencer tracks active writes, an active flush, and a FIFO of prepared work held behind a barrier. A flush starts after all earlier writes end, and later requests remain held until the flush ends. Reads do not delay a flush. Otherwise operations can complete out of order; callers await completion when they need dependent reads or overlapping writes ordered. Validation and preparation errors complete before sequencer admission.

The waiting FIFO is reserved to `MAX_DEPTH` at attachment time. Write and flush completion update it under an IRQ-saving lock, publish their reply, then start a bounded number of eligible records with `start(true)`. These starts use already reserved workers. No sleeping sequencer mutex, allocation, or file operation runs from the completion callback. Failed or cancelled flushes end their barrier; earlier write errors are reported by their own replies and are not aggregated into the flush result. The one-queue attachment cannot reopen until old work retires.

<div class="background">

**Linux: file I/O iterators.** A `bio_vec` names a page, offset, and length; an `ITER_BVEC` iterator presents those ranges to a file’s `read_iter` or `write_iter`. A `kiocb` contains position, flags, and a completion callback. `-EIOCBQUEUED` transfers completion to that callback; an immediate byte count or error completes synchronously. `IOCB_DIRECT` requests direct I/O, bypassing the normal file-cache path where supported. `IOCB_NOWAIT` asks the target to reject work that would have to wait.

</div>

`typedio_block.c` builds an iterator over the leased pages without a payload copy. It attempts inline I/O only when the file has `O_DIRECT`, supports direct and NOWAIT operations, and the request does not exceed the underlying block queue’s byte limit. The attempt uses `IOCB_DIRECT | IOCB_NOWAIT`. Buffered or unsupported paths go directly to a worker. For block devices, exceeding `queue_max_sectors` also selects the worker because Linux refuses the necessary splitting under NOWAIT. The adapter leaves segment and boundary limits to the NOWAIT attempt itself, whose `-EAGAIN` result leads to a retry on the worker. Flush always calls `vfs_fsync` on a worker.

An immediate `-EAGAIN` or `-EOPNOTSUPP` retries without NOWAIT only if the iterator and file position show no progress. Failure to acquire a regular-file write-freeze guard without waiting also defers. A NOWAIT operation can instead return `-EIOCBQUEUED` and later complete with `-EAGAIN`; that callback must hand the same record to a worker without publishing a failed block result.

The adapter’s `inline_state` coordinates that handoff:

| State | Meaning |
|---|---|
| `TIO_BLOCK_SUBMITTING` | The file iterator call has not returned |
| `TIO_BLOCK_RETURNED` | The call returned; the callback may enqueue retry work |
| `TIO_BLOCK_RETRY` | An early callback asked the submitter to enqueue the retry |

A callback seeing `-EAGAIN` changes `SUBMITTING` to `RETRY`, leaving enqueueing to the submitter after the file call returns. If it instead sees `RETURNED`, the callback queues the worker itself. The submitter changes `SUBMITTING` to `RETURNED` after `-EIOCBQUEUED`; seeing `RETRY` makes it queue the worker. This prevents retry from reinitializing an iterator still used by the first call. A separate submitter reference keeps the I/O record alive even when successful completion runs before the call returns.

Workers restore the captured memory-accounting scope and use attachment-time credentials. Cancellation is checked before issuing work; active Linux I/O is not forcibly cancelled. Buffer return, protocol completion, file/reference release, and deferred allocation cleanup converge on exactly one finalization. The embedded work record makes retry and cleanup independent of allocation success in a completion interrupt.

**Current limitation.** The adapter accepts regular files and block devices without a target-specific shared-byte access audit. Direct-I/O flags and worker context do not settle that contract. External file changes and power-loss durability require stronger target policy and validation than a successful round-trip test; see [buffer access](kernelet-buffers.md#synchronization-and-host-access) and the [Block questions](open-questions.md#block-configuration-and-target-contract).

## Building the host half

`typed_io_hostlib` is a freestanding Rust `staticlib` containing the host core, safe backends, global allocator, panic handler, and C-callable entry points. `kernelet/Makefile` builds it offline for `x86_64-unknown-none` with `-Zbuild-std=core,alloc,compiler_builtins`. The flags select static relocation, kernel code model, no red zone, aborting panics, and PLT calls: `-C relocation-model=static -C code-model=kernel -C no-redzone=y -C panic=abort -Zplt=yes`.

<div class="background">

**Linking: a freestanding Rust object.** A static library is an archive of object files. `ld -r --whole-archive` combines them into one relocatable object for Linux’s Kbuild system. Symbol localization hides Rust implementation symbols while leaving the `tio_` entry points visible. The kernel code model and disabled red zone select addressing and stack assumptions suitable for kernel execution.

</div>

The build does not enable `compiler-builtins-mem`, so memory routines resolve to Linux’s symbols. `objcopy` localizes defined symbols other than `tio_` names. An explicit Kbuild copy rule with `FORCE` and `if_changed` imports `typedio_rust.o_prebuilt`; the host does not require `CONFIG_RUST`. This TypedIO workspace is separate from the image workspace, keeping host build settings out of native Asterinas dependencies.

C passes authenticated service context to `tio_service`. Rust calls C shims through `host::sys` and adapter-specific declarations. Host `SpinLock<T>` saves hardware IRQ state; `Mutex<T>` sleeps. The allocator uses accounted Linux storage and embeds a work record for allocation-free deferred freeing. Dynamic allocations retain module code until that free completes. Host Rust panic calls Linux `panic()` and never unwinds. [Lifetime and resource bounds](lifetime-and-resource-bounds.md) describes accounting and the limits of this ownership scheme.
