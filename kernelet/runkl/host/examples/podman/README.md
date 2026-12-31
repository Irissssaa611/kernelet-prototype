# Podman example inputs

Configuration and workload inputs for the host crate’s Podman example.

`storage.conf` selects native OverlayFS storage for the rootful manager. `make install-profile` installs it with the container defaults and the precreate hook, whose metadata paths match this storage driver.
