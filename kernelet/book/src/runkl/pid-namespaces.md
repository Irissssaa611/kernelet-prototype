# PID namespaces in runkl

`runkl` follows Kata's guest-side PID namespace model as its long-term design. For a container requesting a new PID namespace, Asterinas gives the workload a child PID namespace. The workload's initial process becomes PID 1 there, while the guest agent remains in the outer guest PID namespace to supervise it. One Asterinas instance per sandbox isolates different sandboxes, but does not by itself separate the workload from the agent inside that instance.

## Temporary implementation and target design

**TODO — implementation:** Guest PID namespace integration is pending; see [the PID namespace limitation](limitation.md#namespaces-resources-and-devices). The remaining sections define the target behavior.

## What the OCI request means

This entry requests a new PID namespace. A nonempty `path` instead requests joining an existing namespace. This decision covers the new-namespace case. [OCI namespaces](https://github.com/opencontainers/runtime-spec/blob/v1.3.0/config-linux.md#namespaces)

```json
{ "linux": { "namespaces": [{ "type": "pid" }] } }
```

<div class="background">

**Linux: PID namespaces.** A process can have different PID numbers in nested PID namespaces. An outer namespace can identify processes in its descendants, while a child namespace cannot identify processes confined to its ancestors. The first process in a new namespace is PID 1. It adopts orphaned descendants, has special signal semantics, and its termination causes the kernel to terminate the remaining processes in that namespace. [Linux PID namespaces](https://man7.org/linux/man-pages/man7/pid_namespaces.7.html)

</div>

## Agent and workload process identities

The agent remains PID 1 in the outer guest namespace. It creates the workload as PID 1 in a new child namespace and retains the workload's identity as seen from the outer namespace. The workload sees its own namespace-local PID and process tree. Its procfs mount must reflect that view, so `/proc` does not expose the outer agent or unrelated runtime helper processes.

The host PID proxy remains the identity reported through OCI state and `--pid-file`. Host commands reach the agent through the control channel; the agent uses the workload's outer-namespace identity to signal and wait for it. Neither the proxy nor a carrier needs a new host PID namespace to supply these guest semantics. Host and guest PID numbers must never be treated as interchangeable.

## Creation, execution and exit

During `create`, the agent arranges for a child PID namespace before creating the initial workload process. On Linux, `unshare(CLONE_NEWPID)` affects subsequent children rather than moving the calling process; Asterinas must provide the equivalent behavior. The workload process becomes the namespace's init process and waits at the existing start gate. The runtime must create it before starting other processes in that namespace, including guest hooks, so a helper cannot accidentally become its PID 1.

The agent prepares the workload's procfs and other namespace views consistently with this PID namespace. Guest `startContainer` hooks execute in the workload's prepared namespace view. `start` releases the initial process to execute the configured application, whose `getpid()` returns 1.

The agent supervises the workload from the outer namespace. Asterinas applies Linux-compatible namespace-init signal handling, orphan adoption and namespace teardown. When the workload's PID 1 exits, Asterinas terminates its remaining namespace members. The agent retains the initial workload's exit status and reports it through the existing lifecycle protocol; guest cleanup does not replace that result with a helper's status.

Runtime access checks must identify the trusted agent by its actual process identity, rather than granting access to any process whose namespace-local PID is 1. This endpoint selection identifies the protocol owner; it does not establish a separate security boundary between the guest agent and workload. Their isolation from the host is provided by the kernelet.

## Kata comparison

The new-namespace behavior is the same as Kata 4.4.0: the guest agent prepares a container PID namespace, and the guest runtime creates the initial process in it while the agent remains outside. [Agent namespace preparation](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/src/rpc.rs) · [Guest process creation](https://github.com/kata-containers/kata-containers/blob/4.4.0/src/agent/rustjail/src/container.rs)

## Remaining design decisions

**TODO — sharing modes.** Define omitted PID namespace entries and requests to join an existing namespace separately. A host namespace path cannot directly identify a namespace in Asterinas. This decision does not promise host PID sharing or sharing between separate kernelets.

## Acceptance criteria

- The initial workload observes PID 1, and its procfs exposes its own process tree without the outer agent.
- The agent can start, signal and reap the workload through its outer-namespace identity. Host commands continue to use the PID proxy.
- Guest hooks run in the correct namespace without taking the initial workload's PID 1 role. Becoming PID 1 grants the workload no access to private runtime channels.
- Orphan adoption, namespace-init signal handling and termination of remaining processes on init exit follow Linux behavior. Failed creation and deletion reclaim the child namespace, and the recorded container exit result remains the initial workload's result.
