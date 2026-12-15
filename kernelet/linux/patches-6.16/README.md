# Linux 6.16 patches for the development image

The release Dockerfile uses these patches to prepare the runkl build cache.
The checkout continues to use [the Linux 6.12 patches](../patches/) until
the image is published and the follow-up change pins its digest.

`0001-carrier-hooks.patch` ports the carrier hooks and module exports to
Linux 6.16. The endovisor needs the FPU and memory-encryption masks and
an LSM-labelled inode for each tenant address space. Linux 6.16 prohibits
executable mappings on the anonymous-inode filesystem, so the endovisor
will allocate these inodes on its own private mount.

`0002-carrier-user-gs.patch` exports the x86 helpers for reading and writing
the inactive GS base. Apply both patches in filename order with `patch -p1`
at the root of the upstream Linux 6.16 source tree.
