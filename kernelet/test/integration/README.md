# Asterinas integration tests

From `kernelet/`, use `make asterinas-test` for one- and two-vCPU isolation and `make asterinas-console-test` for interactive console handling. The Python and shell checkers accept `--help`.

Both isolation-test sandboxes have a 16 MiB maximum.
The single-vCPU sandbox starts with 16 MiB and the two-vCPU sandbox starts with 4 MiB.
In both cases `MemTotal` is the maximum minus 256 KiB of frame metadata, or 16,128 KiB.
After exercising local services, PID 1 checks that total, free memory, slab usage and allocation peak in `/proc/meminfo`.
