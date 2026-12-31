# hello scenario

Run `make -C kernelet/poc hello` from the repository root.
The hello scenario runs `uapi-check.c` before starting the guest.

With `klet_test_hooks=1`, the test forces allocation of the second carrier to fail.
It keeps the sandbox descriptor open until it receives the exit record.

The accounting test links a second image with 512 KiB of extra CPU-local data.
It waits for the first carrier to pay for the image and grant,
then moves four more carriers to another cgroup after admission but before allocation.
The sandbox's original cgroup should still pay for all four copies.
