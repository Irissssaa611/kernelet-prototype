# Asterinas boot

From the repository root run `make -C kernelet asterinas`. The Python runner configures the workload, starts QEMU and checks serial records. Inside outer Linux, the compiled C launcher creates the sandbox and attaches the packaged guest initramfs. See `python3 run-asterinas.py --help` for runner arguments.
