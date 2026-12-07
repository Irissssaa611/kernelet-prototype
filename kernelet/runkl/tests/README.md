# runkl tests

From `kernelet/`, run `make runkl-test` for the manager VM and `make test-runkl-workflow` for the developer workflow. See `python3 runkl/tests/cli.py --help` for CLI scenario selection.

Run `make test-runkl-image-cache` for incremental linking and installation, checksum invalidation, Make image dependencies and interrupted archive publication checks. These also run before the workflow VM tests, which check that reusing a manager leaves its build artifacts unchanged.

Run `make test-runkl-workflow-errors` to check that failed workflow operations report the cause and recovery action while retaining the underlying command diagnostics in the log.

Run `make test-runkl-kernel-cache` for separate Linux/module build reuse, configuration and source invalidation, missing-output recovery and failed-build retry checks. These run before the workflow VM tests as well.

The VM workflow checks the Docker and Podman storage drivers and retains several containers from the same image to verify that unchanged image layers do not consume another full copy per run. It also checks that progress messages appear on stderr only with `VERBOSE=1`, while the default and `VERBOSE=0` stay concise and workload stdout remains unchanged.
