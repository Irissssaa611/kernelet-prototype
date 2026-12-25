# Stream comparison matrix

`run.sh` runs the same sizes, directions, volumes, and latency case as
`make -C kernelet typedio-vsock-bench`. Start the host's AF_VSOCK peers before
booting with `BENCHMARK=vsock/stream VSOCK=on`. The host helper script is
`kernelet/endovisor/userspace/bench-virtio-vsock.sh`.
