#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Check panic recovery and sandbox termination in the guest serial log."""

import re
import sys
from pathlib import Path


def check(log, strategy):
    """Require recovery only in an unwind build and clean host teardown in both."""
    assert strategy in ("abort", "unwind")
    for marker in ("PANIC-CHECK normal-return", "Printing stack trace:"):
        assert log.count(marker) == 2, marker
    assert len(re.findall(r"\b1: fn 0x[0-9a-f]+ - pc", log)) == 2, "no stack frames"
    assert "PANIC-CHECK explicit-abort" in log
    command = "RUN-TEST: /holder run -k -c /sys/fs/cgroup/sandbox panic 1"
    assert f"{command} abort exited 1" in log, "explicit abort did not terminate"
    assert log.count("PANIC-CHECK IRQ guard count saturated") == 1
    assert log.count(f"{command} irq-overflow exited 1") == 1, "IRQ overflow did not stop the sandbox"
    if strategy == "unwind":
        assert f"{command} catch exited 0" in log, "recovered task did not succeed"
        assert log.count("PANIC-CHECK handler") == 4
        assert log.count("PANIC-CHECK drop") == 2
        assert log.count("PANIC-CHECK recovered twice with destructors") == 1
        for initialized in (0, 2):
            marker = f"PANIC-CHECK recovered segment after {initialized} initialized frames"
            assert log.count(marker) == 1, marker
    else:
        assert f"{command} catch exited 1" in log, "panic did not terminate"
        assert log.count("PANIC-CHECK handler") == 1
        assert "PANIC-CHECK drop" not in log
        assert "PANIC-CHECK recovered" not in log
        assert "PANIC-CHECK abort" in log
    for marker in ("PANIC-CHECK FAIL", "BUG:", "Oops:", "WARNING:", "Kernel panic"):
        assert marker not in log, marker
    assert log.count("holder: no carrier left (module references: 0)") == 3
    assert "INIT: unloaded endovisor" in log
    for resource in ("grant", "kernelet stacks", "carrier records"):
        assert re.search(rf"kernelet: {resource}: [^\n]*, 0 live", log), resource
    assert "INIT: done" in log


if __name__ == "__main__":
    if sys.argv[1:] == ["--help"]:
        print('Usage: check-panic-log.py SERIAL_LOG {abort,unwind}\nCheck panic recovery and sandbox termination in the guest serial log.')
        sys.exit(0)
    check(Path(sys.argv[1]).read_text(errors="replace"), sys.argv[2])
    print(f"panic-test: PASS ({sys.argv[2]})")
