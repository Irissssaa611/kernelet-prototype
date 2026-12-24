# panic scenario

Run `make -C kernelet/poc panic-test` from the repository root. `check-panic-log.py` checks the guest serial output for sandbox termination and host resource cleanup in both builds. The unwind build must also report recovery after a panic with zero or two frames initialized in a five-frame allocation. Use `--help` for the checker's arguments.
