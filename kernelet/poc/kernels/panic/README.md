# Panic recovery kernel

Run `make -C kernelet/poc panic-test` to exercise abort and unwind paths.
In the `irq-overflow` case, the guest deliberately forgets guards until the 31-bit count is full.
The next acquisition must stop the sandbox with exit code 1 without calling the panic handler.
