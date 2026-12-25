# src

`lib.rs` owns module initialization and FFI entry points. C retains one instance reference until detach; accepted handles independently retain their queues and pages.
