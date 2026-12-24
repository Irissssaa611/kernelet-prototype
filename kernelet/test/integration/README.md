# Asterinas integration tests

From `kernelet/`, use `make asterinas-test` for one- and two-vCPU isolation and `make asterinas-console-test` for interactive console handling. The Python and shell checkers accept `--help`.

Each isolation-test sandbox gets 16 MiB for frame metadata, heap allocations and tenant pages. After exercising local services, PID 1 checks the usable total (16,128 KiB), free memory, slab usage and allocation peak in `/proc/meminfo`.
