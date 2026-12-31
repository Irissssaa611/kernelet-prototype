# Panic recovery kernel

Run `make -C kernelet/poc panic-test` to exercise abort and unwind paths. After catching two panics and checking their destructors, the unwind build calls `alloc_segment_with` for five frames. It panics in the metadata callback for the first frame in one run and the third frame in another. Each time, the guest checks that every initialized metadata value was dropped and the number of frames in use returned to its previous value.

In the `irq-overflow` case, the guest deliberately forgets guards until the 31-bit count is full. The next acquisition must stop the sandbox with exit code 1 without calling the panic handler.
