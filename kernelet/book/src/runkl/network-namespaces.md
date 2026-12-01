# Network namespaces in runkl

Each `runkl` sandbox runs one OCI container in its own Asterinas kernel. The guest agent and workload share that kernel's network stack. In the target design, a separate Linux network namespace supplies the sandbox's **host-side network environment** and the identity that container managers discover through the PID proxy. Moving host processes into this namespace does not connect the guest to it.

## Temporary implementation and target design

**TODO — implementation:** Host namespace placement and networking integration are pending; see [the network namespace limitation](limitation.md#namespaces-resources-and-devices). The remaining sections define the target behavior.

## What the OCI request means

The following entry requests a new network namespace. A nonempty `path` instead requests joining an existing namespace. This design defines the new-namespace case; joining an existing namespace remains an open decision. [OCI namespaces](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config-linux.md#namespaces)

```json
{ "linux": { "namespaces": [{ "type": "network" }] } }
```

<div class="background">

**Linux: network namespaces.** A network namespace separates network interfaces, routing tables, ports and firewall rules. Host threads belong to a network namespace, and `/proc/<pid>/ns/net` gives other programs a handle to it. A namespace belongs to the Linux kernel that created it; a guest cannot join it by opening the same path inside its own kernel. [Linux network namespaces](https://man7.org/linux/man-pages/man7/network_namespaces.7.html)

</div>

Docker requests a new network namespace even with `--network=none`. Its `libnetwork-setkey` prestart hook uses the reported OCI PID to locate the container's host network namespace. For `runkl`, that PID identifies the PID proxy. The proxy must therefore expose the sandbox's network namespace before the hook runs. [Docker network hook](https://github.com/moby/moby/blob/v24.0.7/libnetwork/sandbox_externalkey_unix.go)

## Host process placement

For a new network namespace request, `runkl` creates one namespace per sandbox. The PID proxy enters it before starting worker threads or launching the `runkl-sandbox` helper. The helper and its vCPU carriers inherit the same namespace. The caller and container manager retain their original network environment.

The endovisor's sandbox object is not a Linux process and does not itself enter a namespace. Its carriers are Linux tasks; their namespace membership determines the host network environment available to them. Returning the helper to its original cgroup does not change its network namespace.

Future host network backends must create or open the sandbox's network interfaces in this namespace. A backend may enter it temporarily for those operations; unrelated management processes need not remain there. Existing sockets retain their original network association after a namespace switch, so entering the namespace alone does not relocate previously opened network connections.

## Guest networking

The host removes the network namespace entry from the configuration sent to the guest agent. The agent does not create another network namespace for the workload. The guest's separate Asterinas instance provides isolation from the host and other sandboxes, while the trusted agent and workload use the same guest network stack.

For an offline container, the workload can use guest-local networking such as loopback. Its guest sockets do not use the PID proxy's Linux network stack. External connectivity requires a host backend and a guest network device or equivalent interface. Merely creating a host namespace, or letting a Docker hook configure it, does not provide that connection.

## Creation and cleanup

`runkl` establishes the host namespace before reporting the proxy PID to creation hooks. Failure to create or enter the namespace fails container creation. Hooks still follow their specified execution environment; a host network hook reaches the target namespace through the reported PID.

The runtime retains a reference to the namespace for the sandbox's lifetime, including after an unexpected proxy exit. Failed creation and deletion release runtime-owned references and network resources after their users have stopped. Cleanup must preserve manager-owned resources and distinguish the original sandbox from a later container reusing its OCI ID.

## Kata comparison

The host/guest split follows Kata 4.4.0's Go runtime. Kata exposes the VMM PID for host namespace discovery; `runkl` exposes the PID proxy and places its helper and carriers in the same namespace. Kata's shim temporarily enters the target namespace to start the VMM, then restores its previous namespace. [VMM startup](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/sandbox.go) · [Namespace switching](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/network_linux.go) · [Guest namespace filtering](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/kata_agent.go)

## Open decisions

- **External networking.** Define the host backend, guest interface and transport, including how interface configuration, addresses and routes reach Asterinas. The TypedIO or VirtIO data path needs a separate design.
- **Other namespace requests.** Define joining a supplied host namespace and the behavior of host-network requests. Sharing a host namespace does not make the guest share Linux's network stack. An omitted entry must not be presented as providing that equivalence.
- **Namespace ownership.** Choose how to retain and recover the namespace reference after proxy failure, and how to identify runtime-owned interfaces during cleanup.
- **Manager setup ordering.** Define when to inspect interfaces configured by hooks, how to distinguish an offline sandbox from one requiring an unavailable network backend, and how to report unsupported connectivity. The OCI `network` entry alone does not identify Docker's `none` network mode.

## Acceptance criteria

For two sandboxes requesting new namespaces, verify that their proxies report different host network namespace identities and that each helper and carrier shares its proxy's identity. Verify that creation hooks can open the reported namespace and that the manager's own namespace is unchanged.

For an offline workload, verify guest loopback communication and isolation between guests. Exercise failed creation, proxy death and deletion, checking that runtime-owned namespace references are reclaimed and manager-owned resources survive. External-network acceptance belongs to the future data-path design.
