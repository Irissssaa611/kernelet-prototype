# DMA Buffers

```rust
//! Allocate or map a stream, prepare it for host access, then share it
//! through Arc and submit a checked Slice. Only the Block staging pool
//! needs host registration. Error denotes vostd::Error.
```

**Implementation scope** · Repository paths at `dcf1ae3c6`

| Work | Interface and source |
|---|---|
| Reuse | Keep `DmaDirection` and its three markers in `kernelet/vostd/src/mm/dma.rs`. Use `USegment` from `kernelet/vostd/src/mm/frame/segment.rs` and `FrameAllocOptions::alloc_segment` from `kernelet/vostd/src/mm/frame/allocator.rs`. |
| Reuse | Use `Slice::new`, `mem_obj`, `offset` and slice synchronization from `kernel/libs/aster-util/src/mem_obj_slice.rs`. Keep the existing `VmReader` and `VmWriter` in `kernelet/vostd/src/mm/io.rs`. |
| Implement | Keep the `DmaStream` signatures in `kernelet/vostd/src/mm/dma.rs`. Replace the uninhabited field with retained storage. Both constructors return `AccessDenied` today. Implement the size and address traits, synchronization methods and byte access. A device address alone never authorizes host access. |
| New | Add `prepare_for_host` and the registration and lease hooks used by [host buffers](../framework/backend-api.md#host-buffer-access). |

## Allocation and mapping

**Existing signatures requiring implementation**

```rust
impl<D: DmaDirection> DmaStream<D> {
    /// Allocate contiguous untyped frames in sleepable context with
    /// interrupts enabled. Initialize data before publishing it.
    /// Clear recycled bytes before disclosure to another protection domain.
    /// Reject zero with InvalidArgs, byte count overflow with Overflow,
    /// exhaustion with NoMemory and unsupported backing with AccessDenied.
    /// Treat coherent as a hint and verify coherence independently.
    pub fn alloc_uninit(frames: usize, coherent: bool) -> Result<Self, Error>;

    /// Consume a segment and retain its storage for the stream lifetime.
    /// Other aliases can still exist. Verify the coherence hint as above.
    /// Sleepable with interrupts enabled. Return AccessDenied for unsupported
    /// backing, InvalidArgs for an exhausted (empty) segment or NoMemory
    /// for metadata exhaustion. Failure drops this owner.
    pub fn map(segment: USegment, coherent: bool) -> Result<Self, Error>;
}
```

**New registration method**

```rust
impl<D: DmaDirection> DmaStream<D> {
    /// Register the stream for the current instance at pool setup.
    /// Repeated preparation is idempotent.
    /// Sleepable. AccessDenied indicates unsupported backing, NoMemory
    /// metadata exhaustion and NotEnoughResources a registration limit.
    /// Serialize concurrent preparation and publish only one registration.
    /// Keep it private across requests, including intervals with no leases.
    /// On last owner drop or instance revocation, withdraw it under the
    /// registry lock before reuse. Defer freeing until the last lease ends.
    /// Failure leaves no partial grant and permits a later retry.
    /// An unprepared slice fails admission with InvalidResource.
    pub fn prepare_for_host(&self) -> Result<(), Error>;
}
```

## Synchronization and byte access

Delegate permitted byte access to the retained segment’s existing reader or writer
in `kernelet/vostd/src/mm/frame/segment.rs`.
The stream checks direction and wraps the result in the fallible trait interface.

```rust
impl<D: DmaDirection> DmaStream<D> {
    /// Make CPU writes visible to the device. Call after the last CPU
    /// write and before submitting the same stream-relative byte range.
    /// Non-sleeping. May run in softirq context.
    /// Return InvalidArgs for a reversed or out-of-bounds range and
    /// AccessDenied for FromDevice.
    pub fn sync_to_device(&self, range: Range<usize>) -> Result<(), Error>;

    /// Make device writes visible to the CPU. Call after successful
    /// read completion and before CPU access, using the entire
    /// stream-relative byte range submitted to the queue.
    /// Non-sleeping. May run in softirq context.
    /// Return InvalidArgs for a reversed or out-of-bounds range and
    /// AccessDenied for ToDevice.
    pub fn sync_from_device(&self, range: Range<usize>) -> Result<(), Error>;
}

impl<D: DmaDirection> HasVmReaderWriter for DmaStream<D> {
    type Types = VmReaderWriterResult;

    /// Borrow a bounded byte reader without sleeping. ToDevice returns
    /// AccessDenied. Wait for read completion and synchronization first.
    fn reader(&self) -> Result<VmReader<'_, Infallible>, Error>;

    /// Borrow a bounded byte writer without sleeping. FromDevice returns
    /// AccessDenied. Finish CPU writes before synchronizing for submission.
    fn writer(&self) -> Result<VmWriter<'_, Infallible>, Error>;
}
```

## Direction compatibility

For the initial coherent mapping, `size()` is the retained segment's byte size.
Use its physical base for `paddr()` and the same numeric base as the service-local
`daddr()` for this identity-mapped profile only. Never pass it as a Linux DMA mapping.
Check range and direction even when synchronization requires no cache operation.
A permitted empty range succeeds. Use `Slice::sync_to_device()` or
`Slice::sync_from_device()` without a range, or pass `slice.offset().clone()`
once to the underlying stream.

Block v1 uses `Slice<Arc<DmaStream<FromAndToDevice>>>` for both operations.
A disk read grants the host write access to the slice.
A disk write grants the host read access.
The frontend validates the nonempty range before `Slice::new`, which panics on invalid bounds.
Use the existing slice synchronization helpers to apply the offset exactly once.

Native OSTD provides `DmaCoherent` in `ostd/src/mm/dma/dma_coherent.rs`.
The current vOSTD profile has no such type.
Coherent backing for a streaming buffer leaves the streaming API and synchronization sequence intact.
