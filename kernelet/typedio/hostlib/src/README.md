# Host library implementation

`lib.rs` owns module initialization, factory registration, the allocator and panic handler, and C entry points. `vsock.rs` owns the global router, retained Linux wait-record notifiers, and the `tio_vsock_*` entry points used by `/dev/klet-vsock`. C retains one instance reference until detach; accepted handles independently retain their queues and pages. These FFI and allocation boundaries are part of the memory-safety trusted computing base.
