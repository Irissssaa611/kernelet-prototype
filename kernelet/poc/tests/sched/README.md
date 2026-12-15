# sched scenario

Run `make -C kernelet/poc sched-policy` from the repository root. The sched scenario uses `run-sched.c`, `sched-model.py`, `sched-perf.py` to drive the guest or check its serial output. Python scripts accept `--help`.

`make -C kernelet/poc sched-fair` lets one competitor run on either CPU and samples the states of the published carrier PIDs about every 5 ms.
