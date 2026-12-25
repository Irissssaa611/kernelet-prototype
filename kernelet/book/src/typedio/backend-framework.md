# Backend framework

The proposed host half of `typed_io` links into the endovisor kernel module. It resolves attachments, captures and validates messages, retains pages, accounts for accepted work and publishes results. Safe Rust backends implement device policy using that framework and trusted C adapters to Linux.

## Registration and dispatch

At module initialization, host setup registers a factory for each supported protocol. `KLET_ATTACH_DEVICE` asks the factory to construct one instance’s backend and immutable configuration from the holder’s arguments and retained resource. The framework stores both in the attachment. A factory failure publishes no attachment and releases everything acquired during construction. [Discovery and configuration](discovery-and-configuration.md) describes the holder’s inputs and the startup cutoff.

`Queue::try_submit` makes one host service call. On the submitting **carrier**, the Linux task running a kernelet vCPU, the host captures the wire form, validates and reserves all resources, records acceptance and calls `Backend::handle` directly. The handler runs in Linux process context with no framework lock held. This removes a worker handoff from the normal request path.

Handlers are invoked in submission order within a queue. Concurrent submissions must preserve that order through handler entry without holding a framework lock during the call. A backend may take sleeping locks and start asynchronous I/O, as a Linux system call may. It must not wait for that I/O to complete, for the frontend, or for another request. The submitting image must therefore have virtual interrupts enabled; `try_submit` is not suitable for an IRQ callback.

<div class="background">

**Linux: deferred work.** A work queue runs a closure later on a Linux worker task. Unlike inline dispatch, this adds scheduling and queueing costs. Workers keep their own control-group membership, so deferred work does not automatically inherit the carrier’s resource accounting.

</div>

A backend that must perform a blocking operation uses `typed_io::host::defer`, which accepts a `Send + 'static` one-shot closure and returns a `Result`. Allocating or scheduling its work item can fail. The backend must retain ownership until scheduling succeeds and use the ordinary error-completion path on failure. It cannot rely on an allocation from an interrupt completion callback.

Death stops new admission. After carriers stop, the framework calls `Backend::detached` once per caller without holding framework locks. Accepted work and adapters remain owned until their normal cleanup ends. The callback lets Vsock reset surviving peers and lets backends release idle state; it does not forcibly revoke buffers or wait for I/O. Callback state must be synchronized with asynchronous completions. Queue closure marks requests cancelled but does not imply that the whole attachment has detached.

## The backend request handle

An `AcceptedRequest<P>` owns the decoded request, authenticated caller identity and one completion right. `Caller { instance, attachment }` is a copyable host identity established from the service context, never taken from a request field. `RequestError` denotes framework failures, including `BackendDropped`, `Cancelled` and `ReplyTransfer`.

*Proposed host APIs. Private records retain the queue, attachment and instance as required.*

```rust
pub trait Backend<P: Protocol>: Send + Sync {
    fn handle(&self, request: AcceptedRequest<P>);
    fn detached(&self, caller: Caller) {}
}

pub struct AcceptedRequest<P: Protocol> { /* private */ }
pub struct Completer<P: Protocol> { /* private */ }

impl<P: Protocol> AcceptedRequest<P> {
    pub fn caller(&self) -> Caller;
    pub fn message(&self) -> &P::Request;
    pub fn is_cancelled(&self) -> bool;
    pub fn into_parts(self) -> (P::Request, Completer<P>);
    pub fn finish(self, reply: P::Reply);
    pub fn finish_error(self, error: RequestError);
}

impl<P: Protocol> Completer<P> {
    pub fn is_cancelled(&self) -> bool;
    pub fn finish(self, reply: P::Reply);
    pub fn finish_error(self, error: RequestError);
}
```

`message()` borrows the request for inspection or copying through its buffers. `into_parts` separates its message from its completion right. The backend can move the buffers into an adapter and the completer into that adapter’s completion callback. Those owners then have independent lifetimes.

Finishing consumes the completion right, so it cannot publish twice. Finishing an unsplit `AcceptedRequest` first drops its message and returns its buffers. Dropping either unfinished handle publishes `BackendDropped`; forgetting one leaves its request credit charged. Cancellation is observable through `is_cancelled`, but does not itself establish that buffer access ended.

A reply can carry pipe endpoints. If encoding cannot register them, the framework rolls back registration, drops the reply’s resources and publishes `ReplyTransfer` in the reserved result slot. `finish` never returns failure to the backend. Completion publication, error completion and buffer return must be non-sleeping and allocation-free because a Linux callback may invoke them in interrupt context. A reply needing fallible resource registration must use a non-sleeping path or fail into the reserved framework error.

Host handles and supported messages are `Send`; buffer leases also support concurrent byte-access calls under their audited access contract. These properties require the fields themselves to be transferable. The framework does not make a raw-pointer-bearing or thread-bound message safe by hiding it in an `AcceptedRequest`.

Generic completion does not wait for separately owned buffers. Block imposes a stronger rule: every result, including a failure, must follow the end of host buffer access before the frontend releases its BIO. The normal adapter callback below obeys that rule. The generic API does not enforce it if a split completer is dropped while an adapter still owns buffers: `BackendDropped` can then arrive early. Block integration must prevent that ownership path, and a faulty safe backend is not guaranteed correct block data ordering. Page and frame retention prevent freeing and retyping, but do not prevent a pool subrange from being reused by later I/O. No framework completion gate is defined here.

## Example: a memory-backed disk

A RAM disk exercises transfer, leases and host byte copies without a Linux file-I/O submission adapter. Its constructor allocates zeroed, charged storage and advertises the corresponding capacity and transfer limits. A host `Mutex<T>` is a sleeping Linux mutex; the inline handler can use it because it runs in process context.

Before copying any byte, the handler validates read-only policy, segment count, aggregate byte length, logical-block alignment and the entire disk extent using checked arithmetic. A bad later segment must not produce an out-of-range error after earlier segments already changed disk contents. Genuine I/O errors may have different partial-progress semantics; the protocol must state them.

*Proposed handler outline. `read` and `write` validate the whole operation before copying under the disk mutex; they copy disk bytes into `Writable` buffers or disk bytes from `Readable` buffers, respectively. `flush_in_order` observes the same ordering as preceding writes. Both return a block status.*

```rust
struct RamDisk {
    bytes: Mutex<Vec<u8>>,
}

impl Backend<BlockProtocol> for RamDisk {
    fn handle(&self, request: AcceptedRequest<BlockProtocol>) {
        let status = match request.message() {
            BlockRequest::Read { sector, buffers } => self.read(*sector, buffers),
            BlockRequest::Write { sector, buffers } => self.write(*sector, buffers),
            BlockRequest::Flush => self.flush_in_order(),
        };
        request.finish(BlockReply { status });
    }
}
```

The handler borrows the buffers for its copies and never separates them from the request. `finish` drops them before publishing the result. The return records may be processed later in the image. A RAM-disk flush can establish ordering of in-memory writes, but cannot promise survival after loss of its volatile backing. The advertised test-device semantics must make that limitation explicit.

## Example: a block backend

The file-backed device combines a safe per-attachment sequencer with a trusted `BlockTarget` that retains a Linux `struct file`. The holder can supply a regular file or block device. The backend validates operation policy; the adapter receives only the selected file operation, byte range and buffer leases. It does not parse a `BlockRequest`.

The sequencer receives requests in the queue’s ordered handler calls. It tracks active writes, a waiting flush and requests held behind that flush. Earlier writes must end before the flush starts; requests after the barrier remain owned by the sequencer until it ends. Immediate rejection and cancellation must advance this state as well as asynchronous success. Dependent reads or overlapping writes need the ordering promised by the block protocol, not an assumption that completion follows submission order. A replacement queue cannot start until the old queue’s work is quiescent.

*Proposed submission outline. `enqueue` takes ownership without waiting for other requests. The sequencer starts eligible operations using its trusted target.*

```rust
impl Backend<BlockProtocol> for BlockBackend {
    fn handle(&self, request: AcceptedRequest<BlockProtocol>) {
        self.sequencer.enqueue(request);
    }
}

// Inside the sequencer, for an eligible read:
let (message, completer) = request.into_parts();
if let BlockRequest::Read { sector, buffers } = message {
    target.read(sector, buffers, move |status| {
        completer.finish(BlockReply { status });
    });
}
```

The adapter builds a `bio_vec` array from the leases’ retained pages, first-page offsets and lengths, then an `ITER_BVEC` iterator and a `kiocb` completion record for the file’s `read_iter` or `write_iter`. These Linux structures describe page ranges and an asynchronous file operation. The adapter sets `IOCB_DIRECT` when the file was opened with `O_DIRECT`, allowing asynchronous direct I/O on supporting targets. A file that cannot perform the operation asynchronously is serviced on a worker. Flush calls `vfs_fsync` on a worker.

All page vectors and callback state remain owned until Linux stops accessing them. Linux may reject or complete an operation during submission; the adapter must account for immediate and delayed completion exactly once. Allocation or partial submission failure cannot release buffers still accessible to submitted work. The adapter drops every buffer before invoking `done(status)`. `done`, completion publication and sequencer transitions reached from it must be interrupt-safe; they cannot take a sleeping mutex or start a sleepable operation directly from an interrupt callback.

Page-vector storage, work-item capacity and fallible adapter allocation are additional bounds beyond queue admission. Their exact allocation and cleanup arrangements remain to be implemented. The [block design](block.md#safe-host-submission) specifies device ordering and I/O semantics; [buffer access](kernelet-buffers.md#synchronization-and-host-access) states the unresolved cross-kernel access audit. Neither a retained page nor `O_DIRECT` alone proves that an arbitrary file implementation satisfies that contract.

## Building the host half

The existing `endovisor/Makefile` builds C and assembly. The proposed Rust root, `typed_io_hostlib`, is a `staticlib` containing the host half, backends, global allocator, panic handler and C-callable entry points. Cargo builds it for `x86_64-unknown-none` with `-Zbuild-std=core,alloc,compiler_builtins` and these compiler flags:

*Proposed host-library compiler flags.*

```text
-C relocation-model=static -C code-model=kernel -C no-redzone=y -C panic=abort -Zplt=yes
```

<div class="background">

**Linking: a freestanding Rust object.** A static library is an archive of object files. `ld -r --whole-archive` combines all of them into one relocatable object for Kbuild to link into the module. Symbol localization hides Rust implementation symbols from the rest of the module; only names prefixed with `tio_` remain externally visible. The kernel code model and disabled red zone select addressing and stack assumptions suitable for kernel execution.

</div>

Do not enable `compiler-builtins-mem`: memory routines such as `memcpy` must resolve to Linux’s definitions. After combining the archive, `objcopy` localizes symbols other than `tio_` entry points. Kbuild needs an explicit copy rule from the prebuilt object using `FORCE` and `if_changed`; the external-module build cannot rely on the `_shipped` suffix rule. The host does not require `CONFIG_RUST`. Link validation must check the module’s relocations; the intended x86-64 set is `R_X86_64_PLT32`, `R_X86_64_32S`, `R_X86_64_64` and `R_X86_64_PC32`.

The C service dispatcher passes an instance handle, vCPU and scalar operation arguments to `tio_service`. Rust calls Linux through `extern "C"` declarations in its private `host::sys` layer, implemented by shims in the endovisor’s C sources. C and Rust exchange opaque handles and fixed-layout records; they never exchange image-local Rust owners. Host records retain the instance, attachment and module while callbacks can reach them.

The host exposes safe wrappers for an IRQ-saving `SpinLock<T>` and a sleeping Linux `Mutex<T>`. Its allocator uses Linux allocation through shims, with control-group charging where required. Collections use fallible reservation in framework paths where failure must be returned rather than panic. A host Rust panic calls Linux’s `panic()` and never unwinds. Allocation, deallocation and final object destruction must respect their execution context; a general sleepable allocator cannot silently become the last-release path of an interrupt-owned record.
