# Transport implementation

`lib.rs` exports the message API, sealed host-access markers, and buffer digest, rejects simultaneous `host`/`image` features, and supplies resource-free encode/decode contexts for builds with neither feature. `abi.rs` defines shared service records and operation numbers. `message.rs` implements bounded wire conversion. [`host/`](host/README.md) contains trusted Linux integration; [`image/`](image/README.md) implements the vOSTD transport.
