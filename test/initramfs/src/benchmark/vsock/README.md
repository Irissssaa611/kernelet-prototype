# Vsock stream benchmark

The C source and shared benchmark header link to the canonical tools under
`kernelet/endovisor/userspace`. `BENCHMARK=vsock/stream` packages `vsock_bench`
under `/benchmark/bin`. The same AF_VSOCK program runs against either VirtIO
Vsock or the TypedIO frontend. `run.sh` provides a default guest-to-host case;
pass the executable's normal arguments for other directions and sizes.
