# Device backends

`typed_io_backends` forbids unsafe Rust and implements RAM-disk policy, file-backed Block policy and flush sequencing, and the Vsock router. [`src/`](src/README.md) contains those implementations; [`tests/`](tests/README.md) exercises routing and socket behavior using native C shims. Run `cargo test --offline -p typed-io-backends` from the TypedIO workspace; block sequencer unit tests run with the same command.
