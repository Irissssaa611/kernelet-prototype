# Asterinas suites on a kernelet

Build the diskless regression archive with `make -C kernelet asterinas-initramfs AUTO_TEST=regression` from the repository root. Use `asterinas-native` in place of `asterinas-initramfs` to boot it and run the suite. For LTP, set `AUTO_TEST=conformance CONFORMANCE_TEST_SUITE=ltp`. An explicit `ASTER_INITRAMFS` uses that archive's tests and fixture requirements verbatim.

Under `src/`, a relative symlink selects the native source. A directory link shares its entire subtree, including future additions. In directories containing local variants, link each remaining shared file or subtree explicitly. Use a local runner when only the invocation differs. Keep a regular source file here when the test's assertions or setup depend on kernelet facilities. Native runs continue to build from `test/initramfs`.

The local variants cover display-backed VTs, disk-backed filesystem and block-device cases, PCI sysfs, external networking, vsock and the diskless LTP selection. They check for the relevant fixture so the case runs when it is available. The common timerfd regression exercises both kernel configurations and is linked through the shared time subtree.

The build resolves source links in a fresh temporary tree before Nix imports them, preserving relative includes and the shared image recipes. Rebuilding picks up edits and removals in the selected sources without copying files back into either maintained tree.
