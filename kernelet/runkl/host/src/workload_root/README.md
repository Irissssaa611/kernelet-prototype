# Workload root metadata

The workload root builder uses `metadata.rs` to reproduce file metadata for the guest root filesystem.

`source.rs` validates source inodes, sorts directory entries and watches the tree across host hooks.
