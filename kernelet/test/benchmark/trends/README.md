# Benchmark trends

From the repository root, run `python3 kernelet/test/benchmark/trends/collect.py plan evidence/run.json` to create a measurement plan. Use `--help` for collection options. The publication step builds the static dashboard from recorded runs.

`collect.py`, `machine.py` and `systems.py` define the records and measured systems. `measure-ci.sh` collects measurements using the benchmark `Dockerfile`, `osdk-cargo.toml` and `run-gvisor.sh`. `publish.py` appends records to `benchmark-data`; `build.py` generates the site from those records, grouping them by branch. The site root contains main's dashboard, and each encoded branch directory contains its own dashboard. The output directory is replaced on each build and must be separate from the input records.

`site/` contains the dashboard assets. `test_build.py` checks branch isolation, migration from mixed history, and branch URL collisions. From `kernelet/`, run `make test-benchmark-trends`. See the [benchmark guide](../README.md) for CI dispatch and URL examples.

The CI image pins a prebuilt upstream Linux kernel from the `benchmark-linux` branch. CI builds the Kernelet host with the shared benchmark config fragment and checks the resulting config against the published reference. To refresh the baseline, run `make -C kernelet benchmark-linux-baseline` and publish the plain kernel and both resolved configs. Pin the new commit and checksums in the Dockerfile.
