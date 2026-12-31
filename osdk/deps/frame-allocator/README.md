# osdk-frame-allocator

[OSDK](https://crates.io/crates/cargo-osdk) ships this crate as the default physical frame allocator for [OSTD](https://crates.io/crates/ostd) kernels.
It uses OSTD's frame metadata to track free blocks without allocating from the heap.

`FrameAllocator` implements `ostd::mm::frame::GlobalFrameAllocator`.
A kernel registers a static instance with `#[ostd::global_frame_allocator]`.
See `ostd::mm::frame::allocator` in the [OSTD API documentation](https://asterinas.github.io/api-docs) for the allocation interface.

Each CPU caches runs of one to four frames and maintains a local buddy pool.
The local pools exchange free blocks with a shared buddy pool.
If a batch refill fails, the allocator tries to allocate just the requested run.
If allocation still fails, the calling CPU returns its cached runs and local free blocks to the shared pool and retries once.
Other CPUs retain their local free memory.

This crate is part of the [Asterinas](https://github.com/asterinas/asterinas) project.
