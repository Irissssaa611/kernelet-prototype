# Future devices

The two devices below are not designed in detail. Each note states what the common mechanisms already provide and what the device would still have to define.

## TypedIO Filesystem

A filesystem device can reuse typed requests, kernelet buffers, completion credits, and capability-scoped handles. Its protocol must still define lookup, metadata, directory iteration, permissions, and cancellation semantics. Keeping host and kernelet page caches consistent, marking stale cached data invalid, and ordering their locks are additional protocol obligations, not consequences of the queue types. A first implementation should use explicit reads/writes and bounded server requests; host requests to an unresponsive frontend time out without allowing retained memory to be freed prematurely.

## TypedIO Persistent Memory

<div class="background">

**Storage: persistent memory.** Persistent memory retains data across power loss and can be accessed with CPU loads and stores. A write visible to another CPU may still reside only in a volatile cache, so *durability* requires explicit persistence operations and ordering.

</div>

Persistent memory needs a longer-lived mapping capability, beyond the retention of DMA storage that a kernelet buffer provides. Such a capability must remain authoritative across mappings, withdraw access rights (revoke the capability) only after access has stopped, and define persistence ordering and failure behavior. CPU visibility does not imply durability. TypedIO discovery and accounting apply, but this design does not claim that byte pipes or block completion already provide safe direct-access persistent memory.
