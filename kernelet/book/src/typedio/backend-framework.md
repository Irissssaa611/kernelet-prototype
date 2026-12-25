# Backend framework

The **TypedIO host framework** delivers authorized requests, retains buffers, and returns asynchronous results. Safe backends implement device behavior using this framework and Linux adapters.

## Registration and dispatch

The host registers a backend for an authorized device attachment before the kernelet starts. The registration binds the device’s protocol and configuration to its handler; frontend discovery and queue opening refer to this same attachment. The framework dispatches each accepted operation through an `AcceptedRequest`, described below.

<div class="background">

**Linux: worker context.** A work queue schedules deferred work on Linux worker tasks. A *control group* groups tasks for resource accounting and limits. Shared workers keep their own group membership; queuing work does not automatically charge it to the submitting task’s group. See the book’s [CPU accounting discussion](../design/sharing-a-processor-politely.md).

</div>

Handlers run on bounded Linux work queues after the framework releases its service locks. This lets the *carrier*, the Linux task running a kernelet vCPU, return to kernelet execution; see [Tasks and virtual CPUs](../design/tasks-and-virtual-cpus.md). A handler may submit asynchronous Linux I/O, but must not wait for the frontend to make progress. When the kernelet stops, dispatch stops, while the framework retains the backend and adapter state needed by outstanding work.

## The backend request handle

The framework constructs one `AcceptedRequest<P>` per accepted operation of protocol `P`. It holds the message, the authenticated caller identity, and the reserved reply slot, independently of frontend request state. The message is a value of the protocol’s request type as the host build compiled it, and it owns its resources: each [`KletBuf`](kernelet-buffers.md) in it keeps its storage allocated for as long as it exists.

*Proposed common host APIs. `Caller` identifies the authenticated originating instance and attachment; `RequestError` is the framework error that a [completion](requests-and-completions.md) can carry.*

```rust
/// Handles accepted operations for a registered device of protocol `P`.
pub trait Backend<P: Protocol>: Send + Sync {
    fn handle(&self, request: AcceptedRequest<P>);
}

/// Owns an accepted operation: its message and its right to complete.
pub struct AcceptedRequest<P: Protocol> { /* private message and framework record */ }

impl<P: Protocol> AcceptedRequest<P> {
    /// Returns the identity established by the framework during admission.
    pub fn caller(&self) -> Caller;

    /// Borrows the message, to inspect it or to use its buffers in place.
    pub fn message(&self) -> &P::Request;

    /// Separates the message, with its buffers, from the right to complete
    /// the request.
    pub fn into_parts(self) -> (P::Request, Completer<P>);

    /// Drops the message, which returns the buffers still in it, then
    /// completes the request with `reply`.
    pub fn finish(self, reply: P::Reply);

    /// Drops the message, then completes the request with an error.
    pub fn finish_error(self, error: RequestError);
}

/// The right to complete one accepted request.
pub struct Completer<P: Protocol> { /* private framework record */ }

impl<P: Protocol> Completer<P> {
    /// Completes the request with `reply`.
    pub fn finish(self, reply: P::Reply);

    /// Completes the request with an error.
    pub fn finish_error(self, error: RequestError);
}
```

`message()` lets a backend inspect the operation, and use its buffers in place, before it decides what to do. `into_parts` separates the two things that a backend usually sends different ways: the message, whose buffers go to wherever the I/O is performed, and the `Completer`, which goes to wherever the result becomes known. Once separated, the two are independent. A backend can move a `KletBuf` into a Linux adapter’s record of outstanding I/O, or into a pool of its own, and it can finish the request before or after it drops the buffer.

Both handles offer `finish` and `finish_error`. Each consumes the handle and supplies the result: the framework appends a tagged completion and signals the queue’s IRQ line if delivery is enabled. The protocol parameter fixes the reply type, so a backend cannot finish a block request with a Vsock reply. Neither handle can be cloned, so a request cannot complete twice. Finishing an `AcceptedRequest` drops its message first. A backend that never separates a request thus returns every buffer of the request before the reply is queued, with no release step of its own.

An `AcceptedRequest` and a `Completer` are `Send`, so a backend can queue them or pass them to another context. The framework asserts this for every protocol. The assertion is sound because the host’s Rust form of a message owns no state bound to a thread, and a raw-pointer field in it is only an address. A message taken out by `into_parts` is `Send` only if its fields are, as for any Rust type. A `KletBuf` is, and so is a `BoundedVec` of them; a message that holds a raw pointer is not, so a backend moves such a message inside its `AcceptedRequest` and separates it where it is used.

Dropping an `AcceptedRequest` or a `Completer` without finishing completes the request with an error; forgetting one leaves the request charged against bounded outstanding work. Neither action ends the host’s hold on storage beneath active Linux I/O, because only dropping a `KletBuf` does, and a Linux adapter owns the buffers that it has submitted until Linux has finished with the pages. Teardown follows the same [lifetime rules](lifetime-and-resource-bounds.md).

## Example: a memory-backed disk

The smallest backend that handles buffers serves a disk from host memory. It needs no Linux adapter, so every step of a buffer’s life on the host appears in safe backend code.

*Proposed safe backend. `Mutex` is the host’s sleeping lock, which a handler may take because it runs on a worker. `Sector::byte_offset` and the two error statuses are assumed parts of the block protocol. This is a test device, not a conforming disk: its data does not survive power loss, so `Flush` only reports success, and it omits the alignment checks and the flush ordering that the [block design](block.md) requires of a real backend.*

```rust
/// A disk whose contents live in host memory.
struct RamDisk {
    bytes: Mutex<Vec<u8>>,
}

impl Backend<BlockProtocol> for RamDisk {
    fn handle(&self, request: AcceptedRequest<BlockProtocol>) {
        // Use the buffers in place: borrow them for the duration of the copies.
        let result = match request.message() {
            BlockRequest::Read { sector, buffers } => self.read(*sector, buffers),
            BlockRequest::Write { sector, buffers } => self.write(*sector, buffers),
            BlockRequest::Flush => Ok(()), // Memory has nothing to persist.
        };
        let status = match result {
            Ok(()) => BlockStatus::Success,
            Err(status) => status,
        };
        // Finishing drops the message, which returns the buffers, then replies.
        request.finish(BlockReply { status });
    }
}

impl RamDisk {
    /// Copies from the disk into the buffers that the host may write.
    fn read(&self, sector: Sector, buffers: &[KletBuf<Writable>]) -> Result<(), BlockStatus> {
        let disk = self.bytes.lock();
        let mut start = sector.byte_offset().ok_or(BlockStatus::OutOfRange)?;
        for buffer in buffers {
            let end = start.checked_add(buffer.len()).ok_or(BlockStatus::OutOfRange)?;
            let source = disk.get(start..end).ok_or(BlockStatus::OutOfRange)?;
            buffer.write_bytes(0, source).map_err(|_| BlockStatus::IoError)?;
            start = end;
        }
        Ok(())
    }

    /// Copies from the buffers that the host may read onto the disk.
    fn write(&self, sector: Sector, buffers: &[KletBuf<Readable>]) -> Result<(), BlockStatus> {
        let mut disk = self.bytes.lock();
        let mut start = sector.byte_offset().ok_or(BlockStatus::OutOfRange)?;
        for buffer in buffers {
            let end = start.checked_add(buffer.len()).ok_or(BlockStatus::OutOfRange)?;
            let destination = disk.get_mut(start..end).ok_or(BlockStatus::OutOfRange)?;
            buffer.read_bytes(0, destination).map_err(|_| BlockStatus::IoError)?;
            start = end;
        }
        Ok(())
    }
}
```

The handler never takes a buffer out of the request. It borrows the buffers for the copies, and `finish` then returns them and queues the reply, in that order. The backend has no release step to perform, and no call names an object of the kernelet. The compiler rejects a call to `finish` while a copy still borrows a buffer. The access types do their part as well: `read` cannot call `read_bytes` on its buffers, nor `write` call `write_bytes` on its own.

This backend exercises a `KletBuf` from acceptance to release without any trusted Linux wrapper. It is therefore the proposed first implementation step; see [costs and validation](performance-and-validation.md#costs-and-validation).

## Example: a block backend

The backend for a real disk cannot finish inside its handler, because Linux performs the I/O asynchronously. It combines a safe per-attachment sequencer with a `BlockTarget` for an authorized Linux block-device range. The sequencer implements operation selection, range policy, and flush ordering. The target, a trusted adapter, builds the Linux BIOs. The registered handler feeds the sequencer and returns; see the [block design](block.md).

*Proposed safe backend and registration. Host setup supplies `registry`, an authorized `attachment`, and a matching `target`; `attach` binds the protocol to its backend and returns a registration handle retained by host setup. `enqueue` orders requests as the block design specifies and calls `start` when a request’s turn comes; `write_ended` and `flush_ended` update that order. The accessors that this ordering needs are an [open question](open-questions.md). `BlockStatus` is `Copy`.*

```rust
struct BlockBackend {
    sequencer: Arc<BlockSequencer>,
}

impl Backend<BlockProtocol> for BlockBackend {
    fn handle(&self, request: AcceptedRequest<BlockProtocol>) {
        self.sequencer.enqueue(request);
    }
}

impl BlockSequencer {
    /// Starts a request whose turn has come.
    fn start(self: &Arc<Self>, request: AcceptedRequest<BlockProtocol>) {
        let (message, completer) = request.into_parts();
        let sequencer = Arc::clone(self);
        match message {
            BlockRequest::Read { sector, buffers } => {
                // The target owns the buffers until the Linux I/O has ended.
                // It then drops them, which returns them, and reports the status.
                self.target.read(sector, buffers, move |status| {
                    completer.finish(BlockReply { status });
                });
            }
            BlockRequest::Write { sector, buffers } => {
                self.target.write(sector, buffers, move |status| {
                    completer.finish(BlockReply { status });
                    sequencer.write_ended(status); // May release a waiting flush.
                });
            }
            BlockRequest::Flush => {
                self.target.flush(move |status| {
                    completer.finish(BlockReply { status });
                    sequencer.flush_ended(); // Releases the requests held behind it.
                });
            }
        }
    }
}

let registration = registry.attach::<BlockProtocol>(
    attachment,
    Arc::new(BlockBackend { sequencer: BlockSequencer::new(target) }),
)?;
```

The sequencer owns a request until its turn comes. `start` then splits the request: the buffers move into the target, which keeps them in its record of outstanding I/O, and the `Completer` moves into the closure. When the Linux I/O and any copy-back have ended, the target drops the buffers, which returns them, and then calls the closure with the final status. The return records thus precede the reply in the queue, as the block protocol requires. A request that the target cannot start, for example because it lies outside the authorized device range, takes the same path: the target drops the buffers and reports an error status. The closure also tells the sequencer that a write or a flush has ended, which lets the sequencer hold a flush behind earlier writes.

The division of work matches the division of trust. The safe sequencer reads the request and chooses the operation, the sector, and the buffers. The trusted target sees only the arguments that it is given, and never interprets a `BlockRequest`.

The [host submission section](block.md#safe-host-submission) specifies the adapter’s obligations. The [Vsock example](vsock.md) shows a different backend using the same request/completion mechanism to route control messages.
