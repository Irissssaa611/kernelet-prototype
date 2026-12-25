# vOSTD irq

The interrupt module provides the guest interrupt state and guards used by vOSTD.

`line.rs` allocates 256 instance-local TypedIO lines. Clones retain numbers while
owning callbacks independently. Dispatch snapshots strong line owners while
atomically clearing shared bits, preventing reuse until old dispatch finishes.
Removing callbacks synchronizes with dispatch; callbacks must not unregister
callbacks on their own line. Host bindings retain clones until publication stops.
The trusted transport cleanup hook runs on device IRQs and timer ticks with a
bounded per-queue budget supplied by the transport.
