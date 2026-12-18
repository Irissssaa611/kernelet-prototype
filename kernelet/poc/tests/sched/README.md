# sched scenario

Run `make -C kernelet/poc sched-policy` from the repository root. The sched scenario uses `run-sched.c`, `sched-model.py`, `sched-perf.py` to drive the guest or check its serial output. Python scripts accept `--help`.

`make -C kernelet/poc sched-preempt` pins one Linux competitor to each of CPUs 0 and 1. Both must complete a batch before the sandbox starts and make further progress during the run. `make -C kernelet/poc sched-fair` lets one competitor run on either CPU and samples the states of the published carrier PIDs about every 5 ms.

`check-slices.py` reads one grant report per boot for `sched-preempt` and `sched-slice`. It checks the counters by name, so their order in the serial log can change.
