# core

The `typed_io` no_std crate provides messages, shared ABI definitions and feature-selected host/image modules. Select exactly one half in a real build; neither feature builds the common test surface.

`Backend::cancelled()` is a default no-op cancellation notification, invoked after
CANCEL marks an unfinished request or CLOSE_QUEUE marks the queue's requests.
It runs without framework locks and must be bounded, non-sleeping, and
allocation-free, including when closure occurs in interrupt context. It may race
with dispatch and other callbacks. A backend retaining posted work must serialize
its scan of `Completer::is_cancelled()` with insertion, checking the flag before
retaining a new completer. Dropping a cancelled completer publishes Cancelled;
POP still returns its credit, and RETIRE_QUEUE still requires draining.
Vsock uses a preallocated, spin-locked receive list bounded by its event limit,
so cancellation/closure needs neither control traffic nor a cleanup worker.
CANCEL returns ENOENT for completed requests, including unread completions;
callers must continue to POP those completions.

`export_abi.py` exports integer definitions from `src/abi.rs` to C or standalone Rust (`--format rust`), with `--constant` selecting names. `../abi.mk` generates the header for C consumers; vOSTD invokes the exporter from its build script.
