# Development image

The Dockerfile and Bake definition produce the development image pinned in `kernelet/DOCKER_IMAGE`. The release workflow invokes `kernelet/tools/docker/build-ci-image.sh IMAGE` at the repository root. Use `--help` for its command line.

The image build runs `make crates` to cache the dependencies in the workspace lockfiles, including the TypedIO workspace’s, for offline tests. Before building the Asterinas guest, the test job checks the entire root workspace with `cargo fetch --offline`. A change to an optional dependency such as `tdx-guest` can therefore require a new image even when the guest runs without TDX.

If a rebase adds a dependency that the pinned image lacks, follow the [image release procedure](../../README.md#building-and-running). Include a file change in the release PR. Squashing an empty commit can leave `main` unchanged, so no push triggers the release workflow.

The development image also caches the Nix benchmark package and its dependencies.
The benchmark runner still builds from the revision under test so that changes to the scripts or binaries take effect.
