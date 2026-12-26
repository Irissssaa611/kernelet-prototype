# TypedIO

TypedIO connects safe device protocols, Asterinas frontends, and host backends through the endovisor’s typed I/O service. This independent Rust workspace contains the common, host, and image transport implementations; Block and Vsock are implemented. See the [TypedIO book](../book/src/typedio/README.md) for the design and contracts and the [launcher documentation](../README.md) for device attachment options.

| Directory | Purpose |
|---|---|
| `core/` | `typed_io`: messages, queues, retained buffers, byte pipes, and host/image transport halves |
| `derive/` | `typed_io_derive`: message wire layouts and compatibility digests |
| `protocols/` | Safe Block and Vsock protocol definitions |
| `backends/` | Safe RAM disk, file-backed block policy, and Vsock router |
| `hostlib/` | Trusted C entry points, allocator, and panic handler linked into the endovisor |

The image half integrates with [vOSTD](../vostd/README.md) services and IRQ lines and the [Asterinas frontends](../asterinas/typedio/README.md). The host half uses the endovisor’s Linux adapters, including file-backed `BlockTarget` I/O and `/dev/klet-vsock`. The shared experimental `KLET_VERSION` remains 0; rebuild the module, host tools, and images together after interface changes.

## Contracts

[`core/src/abi.rs`](core/src/abi.rs) defines service operations and control layouts. Queue operations and their errors are described in [Requests and completions](../book/src/typedio/requests-and-completions.md); implemented pipe operations and endpoint descriptors are described in [Byte pipes](../book/src/typedio/byte-pipes.md). Pipe failures include `EPIPE` and `ECONNRESET`. [Interrupts](../book/src/typedio/interrupts.md) describes one-shot delivery, per-bit pending-line acknowledgement, and queue cleanup.

[Protocols and messages](../book/src/typedio/protocols-and-messages.md) describes derived `<Type>Wire` records. [TypedIO Block](../book/src/typedio/block.md) defines sector addressing, per-target configuration, status values including `NoSpace`, and the single ordered queue supported by each block backend. RAM-disk flush orders volatile copies; file-backed flush calls Linux `vfs_fsync`. [TypedIO Vsock](../book/src/typedio/vsock.md) describes connection setup and demand-driven stream notifications.

[Lifetime and resource bounds](../book/src/typedio/lifetime-and-resource-bounds.md) describes leases and allocation. The host [module documentation](core/src/host/registry.rs) and [Vsock router documentation](backends/src/vsock/mod.rs) state lock ordering. Safe protocols and backend policy depend on the trusted core halves, derive macro, `typed_io_hostlib`, vOSTD, endovisor C adapters, and Linux for memory safety.

## Build and validation

Run native tests from this directory:

```sh
cargo test --offline -p typed-io --features host
cargo test --offline -p typed-io -p typed-io-derive --no-default-features
cargo test --offline -p typed-io-backends
cargo fmt --check
```

This workspace has its own `Cargo.lock`. Tests build offline from the crates cached in the pinned development image. Every crate version here must also appear in the repository’s root `Cargo.lock`, so that the crates cached for Asterinas satisfy this workspace too; `make check-layout` enforces this. After a dependency change, pin a differing version with `cargo update -p NAME@VERSION --precise ROOT_VERSION`.

Host tests use mock C shims; they cover transport state, pipe behavior, and Vsock routing without loading Linux code. From `kernelet/`, build the module, image, and integration archives with:

```sh
export CARGO_NET_OFFLINE=true VDSO_LIBRARY_DIR=/root/linux_vdso
export LINUX_MIRROR=file:///opt/kernelet/linux
make stage-asterinas typedio-vsock-archive typedio-block-archive
make -C endovisor/userspace
```

Runtime validation requires KVM: `make typedio-block-test`, `make typedio-vsock-test`, and `make -C endovisor/userspace qemu-test`. See the [integration tests](../test/integration/README.md) and [performance results](../book/src/typedio/performance-results.md) for coverage and measurements.

Cargo package names are `typed-io`, `typed-io-derive`, `typed-io-protocols`, `typed-io-backends`, and `typed-io-hostlib`; Rust imports retain underscores. `abi.mk` wires generated C constants into builds. Run `make -C .. clippy-typedio` for common, backend, freestanding hostlib, and image lint coverage. The host archive reads the configured Linux tree’s IBT, retpoline, return-thunk and SLS settings; the build checks that the pinned Rust compiler supports the required flags and runs objtool on the copied object. Linux itself need not enable `CONFIG_RUST`.
