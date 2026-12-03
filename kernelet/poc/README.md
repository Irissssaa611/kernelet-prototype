# Pre-Asterinas proof of concept

These seven small kernels exercise the endovisor and vOSTD in isolation. From `kernelet/`, use the following commands in the Kernelet development image.

```sh
make -C poc hello
make -C poc test
make -C poc bench
```

Each scenario in the Makefile stages its image, host drivers and command files in the outer Linux initramfs. The Linux init executes `run-test` for command sequences. The `holder` command registers images and runs sandboxes. The sched and mem drivers use the same lifecycle with their own observations.

See [kernels](kernels/README.md) for the guest crates and [tests](tests/README.md) for the drivers, log checkers and measurement scripts.
