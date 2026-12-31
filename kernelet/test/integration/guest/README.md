# Guest integration fixtures

The Make rules package the isolation and console programs into their corresponding guest archives. `typedio-block.c` is a destructive PID 1 block fixture with its own archive, built by `make typedio-block-archive` from `kernelet/`. It checks raw I/O and filesystem persistence on a disposable disk; see the [integration README](../README.md) for coverage and execution.
