# Device protocols

The `typed-io-protocols` package (`typed_io_protocols` in Rust) forbids unsafe Rust and defines shared [Block](src/block.rs) and [Vsock](src/vsock.rs) messages. Its `host` and `image` features select the matching transport resources; endpoint-bearing Vsock events and the protocol are enabled for either feature. See the [source overview](src/README.md) and the [TypedIO book](../../book/src/typedio/README.md).
