# runkl tests

From `kernelet/`, run `make runkl-test` for the manager VM and `make test-runkl-workflow` for the developer workflow. See `python3 runkl/tests/cli.py --help` for CLI scenario selection.

Run `make test-runkl-image-cache` for Make dependency and interrupted archive publication checks. These also run before the workflow VM tests.
