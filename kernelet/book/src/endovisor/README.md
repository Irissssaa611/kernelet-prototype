# Endovisor interfaces

The endovisor is the Linux kernel module that loads and runs kernelets, exposing a user-space interface to host programs and a host-service interface to vOSTD.

- [Carrier scheduling isolation and time slice extensions](carrier-scheduling.md) defines when the host must reconsider scheduling and how vOSTD can return a time slice extension.

<!-- TODO: Define the endovisor UAPI and host-service ABI, including image requirements and caller obligations. -->
