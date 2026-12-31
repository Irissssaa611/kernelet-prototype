# Future devices

The two devices below are not designed in detail. Block and Vsock are implemented; neither device below has a TypedIO protocol, backend, or frontend. Each note identifies reusable mechanisms and the additional contract it needs.

## TypedIO Filesystem

A filesystem device could reuse typed requests, kernelet buffers, completion credits, and attachment-scoped authority. Filesystem object handles would need their own protocol and lifetime rules. Its protocol must define lookup, metadata, directory iteration, permissions, and cancellation. Explicit reads and writes do not by themselves keep host and guest caches consistent. The initial export must specify who may modify it and whether guest caching is disabled, the export is exclusively controlled, or an invalidation protocol maintains coherence.

Host-originated invalidation or recall events need posted receive requests, as in Vsock, or another separately designed event channel. They are not reverse calls through the ordinary frontend submission queue. A timeout can end a frontend operation or abandon a protocol exchange; it cannot free storage still accessible to host work. Cache ownership, invalidation, and lock ordering must be settled before a filesystem frontend can rely on them.

## TypedIO Persistent Memory

<div class="background">

**Storage: persistent memory.** Persistent memory retains data across power loss and supports CPU loads and stores. A write visible to another CPU may still reside in a volatile cache. Making it durable therefore requires persistence operations and ordering, not just a memory barrier for CPU visibility.

</div>

Current grants contain ordinary Linux pages. vOSTD translates them using grant metadata and page backlinks; a host-owned persistent-memory range does not automatically satisfy that representation. A `KletBuf` lease retains pages for host I/O and supplies no authority to insert arbitrary host storage into tenant page tables.

Direct mappings require a separate contract for backing provenance, mapping attributes, tenant page-table insertion and removal, translation-cache invalidation, revocation, and persistence operations. Revocation must stop access before reclaiming a mapping or its backing. TypedIO discovery and accounting could support such a device, but byte pipes and Block completion do not supply this mapping contract.
