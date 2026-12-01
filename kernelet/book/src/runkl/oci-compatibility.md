# OCI compatibility in runkl

`runkl` follows **Kata's compatibility model**: the host manages a sandbox, and a guest agent prepares and supervises its workload. Kernelets provide a VM-like abstraction without hardware virtualization; each sandbox runs one Asterinas kernel and one container. This chapter defines the intended contract against the [OCI Runtime Specification v1.3.0](https://github.com/opencontainers/runtime-spec/tree/v1.3.0), including deliberate differences. Implementation gaps belong in [Current limitations](limitation.md).

Following Kata does not mean complete OCI conformance. Both Kata and runsc adapt or omit some OCI behavior, as the hook examples below show. Comparisons here use **Kata 4.4.0** and **runsc release-20261123.0**; where Kata's Go and Rust runtimes differ, the relevant path is identified. Existing runkl decisions, such as its seccomp policy, take precedence over a general preference to follow Kata.

## Lifecycle and process identity

The target lifecycle is `creating → created → running → stopped`. A stopped instance cannot restart; a manager must create a new instance. The caller can rely on these operations:

- **Create** prepares the configured environment and completes creation hooks without executing the application. Subsequent edits to `config.json` do not alter the instance.
- **State** returns the ID, OCI version, status, absolute bundle path and supplied annotations. An unknown ID is an error. In `created` and `running`, the reported PID identifies the host PID proxy.
- **Start** accepts only `created`, requires `process`, and executes the configured application after its start hooks. It returns after `poststart`; successful startup does not imply that the application is still alive when the caller next queries it.
- **Kill** delivers the requested signal to the prepared or running workload. Successful delivery does not imply termination.
- **Delete** releases runtime-owned resources, preserves caller-owned resources and makes the ID reusable. As a runc-compatible extension, ordinary deletion may terminate and remove a `created` container; OCI requires stopped-only deletion. Deleting a running container requires `--force`.

The [runtime operation flow](runkl-design.md#runtime-operation-flow) defines coordination and cleanup. The guest agent reports workload exit, while the PID proxy provides host signal and wait behavior. The proxy is **not the guest process itself**: `/proc/<pid>/root` exposes its host filesystem view, and entering its host namespaces does not enter Asterinas. Host and guest PIDs are distinct identities. [PID proxy contract](runkl-design.md#why-a-pid-proxy)

Container-manager integration is a separate contract. Podman/conmon uses the runc-compatible CLI and host process supervision. Containerd uses its Task API through a shim, which can report guest exits without one host process per guest process. Neither manager integration nor Linux syscall compatibility proves OCI conformance. [Manager integration](runkl-design.md#integration-and-code-organization)

## Lifecycle hooks

<div class="background">

**OCI: hook environments.** Hooks are executables configured in `config.json` and receive container state as JSON on stdin. OCI specifies where their executable paths resolve and where they execute. The runtime environment belongs to the host; the container environment belongs to the workload. These views are separate across a kernelet boundary. [OCI hook definitions](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config.md#posix-platform-hooks)

</div>

`runkl` preserves the following stage order. Hooks within each list run sequentially, with the configured arguments, environment and timeout. Host hooks use the runtime's host credentials; guest start hooks use the workload credentials. State contains the OCI version, ID, current lifecycle status, bundle and annotations, with the proxy PID for host hooks and the workload PID as seen by guest hooks when a live PID is required.

- **`prestart`** remains supported for older bundles. The host resolves and executes it during create, after environment preparation and before the guest switches to the workload root, as OCI requires.
- **`createRuntime`** follows `prestart` in the host runtime environment. The guest mount view must be prepared, but the proxy PID does not provide a host `/proc` route into it. This limits hooks that assume native Linux mount-namespace access.
- **`createContainer`** follows `createRuntime`, before the guest root switch. OCI requires a host-resolved executable to run in the container namespace. **The runkl target instead follows Kata's Rust VM runtime:** execute the host program in the sandbox's host network namespace, exposed by the proxy. Its filesystem and process environment remain on the host. This is a deliberate OCI deviation, not guest execution. [Kata execution path](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime-rs/crates/runtimes/virt_container/src/container_manager/manager.rs#L101-L123)
- **`startContainer`** runs during start, before the application executes. The guest agent resolves the executable in the workload root and runs it in the workload's prepared namespace view, following OCI and Kata's Rust guest-hook path. [Kata guest execution](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/rustjail/src/container.rs#L814-L842)
- **`poststart`** runs on the host after application execution begins and before start returns, following OCI.
- **`poststop`** runs on the host after container resources are deleted and before delete returns, following OCI. It receives stopped state; it must not depend on a live workload or proxy.

A creation or startup hook failure, including a timeout or failed `poststart`, makes the operation fail and initiates stop, destruction and `poststop`. A failed `poststop` produces a warning; remaining hooks and cleanup continue. Read-only state queries, including queries from a hook, must remain possible. [OCI failure rules](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/runtime.md#lifecycle)

A host hook's effects reach the workload only through an explicit interface. For example, writing `/data/ready` from a guest `startContainer` hook changes the workload's filesystem directly. Writing the corresponding exported host file can reach a virtio-fs workload, but mounting a filesystem beside the proxy does not automatically mount it in Asterinas. The selected [filesystem backend](host-bind-mounts.md) defines visibility; a copy-based backend does not promise live updates.

**TODO — implementation:** see [hook adaptation and snapshot limits](limitation.md#hooks-process-management-and-transport).

**Comparison.** The target host/guest hook placement follows [Kata's hook design](https://github.com/kata-containers/kata-containers/blob/4.4.0/docs/design/hooks-handling.md), using its Rust runtime for `createContainer` and `startContainer`. It does not adopt the Go runtime's removal of bundle hooks before sending the configuration to the agent. [Go agent request](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/runtime/virtcontainers/kata_agent.go#L1056-L1062) Runsc, in contrast, warns and skips configured `startContainer` hooks. [Runsc start path](https://github.com/google/gvisor/blob/release-20261123.0/runsc/container/container.go) Kata's host-side `createContainer` adaptation and runsc's skipped start hooks are concrete limits to full OCI compatibility; their ability to run containers does not remove those differences.

## Configured workload environment

The guest applies the requested arguments, environment, working directory, credentials and supported process attributes. Non-terminal workloads have separate stdin, stdout and stderr; terminal workloads use a guest PTY with bidirectional input and output. [Process preparation](runkl-design.md#create-establish-the-sandbox-and-prepare-the-workload) · [Streams and terminals](runkl-design.md#standard-streams-and-terminals)

The detailed contracts remain in their topic documents:

- **Filesystems:** mounts retain their configured order and access restrictions. The user selects filesystem sharing or block storage; copied host files are not live binds. [Filesystem backends and host mounts](host-bind-mounts.md)
- **Namespaces:** a requested child PID namespace gives the workload PID 1 while the agent supervises from outside it. Networking uses a host sandbox namespace and a separate guest network stack; host namespace membership alone does not supply connectivity. Joining existing host namespaces and other unresolved namespace policies remain explicit design questions. [PID namespaces](pid-namespaces.md) · [Network namespaces](network-namespaces.md)
- **Resources:** host cgroups account for the sandbox; guest cgroups manage guest processes. A cgroup mount exposes the guest hierarchy and does not itself configure limits. Guest grouping, limit translation and overhead accounting need further design. [Cgroup placement and controls](oci-linux-settings.md#linuxcgroupspath) · [Cgroup mounts](cgroup-mounts.md)
- **Devices and security:** the host device policy governs sandbox access, while guest device access uses guest policy. Masked/read-only paths apply inside Asterinas. The agreed sysctl policy skips every failed setting; seccomp always warns and skips the supplied filter. These last two policies are deliberate differences, not promises to enforce them later. [OCI Linux settings](oci-linux-settings.md)

The topic documents explain specific Kata differences. For example, Kata can opt into guest seccomp, while runkl deliberately cannot. Matching Kata's default therefore does not mean matching every supported Kata configuration.

**TODO — implementation:** current filesystem, namespace and resource gaps are maintained in [Current limitations](limitation.md).

## Unsupported requests and verification

Unless a documented policy explicitly adapts or skips a request, failure to establish its required behavior must fail the operation. Diagnostics identify the affected field or hook. An accepted request is not evidence that its requested isolation or restriction was enforced. The `features` output must describe implemented capabilities; extensions and annotations must state their changed semantics and cannot turn a deviation into OCI conformance.

Contract tests must observe the results: lifecycle transitions and signal/exit behavior; hook order, execution views and failure cleanup; and the filesystem, namespace and resource properties specified by the linked designs. Run manager tests separately, retaining the configuration that actually reaches runkl. Detailed checks live in the [acceptance chapter](runkl-design.md#acceptance-criteria) and topic documents; implementation gaps and temporary exceptions are maintained only in [Current limitations](limitation.md).
