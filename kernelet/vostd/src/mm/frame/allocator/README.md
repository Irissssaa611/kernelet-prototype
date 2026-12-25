# Balloon operations

`balloon.rs` wraps the buddy allocator. A low-watermark refill can take scattered pages from the [balloon list](balloon/README.md). After an allocation failure, vOSTD first looks for a block that can supply the entire aligned run. It reserves the run before mapping it in batches. Only mapped pages enter the pools.

If another vCPU takes the new run before the caller can allocate it, the caller can request another run. When no full run fits, smaller ranges may still merge with free pages in the buddy pools. A partial transfer or a refill from scattered pages gets one final allocation attempt.

On a Linux reclaim interrupt, vCPU 0 takes free pages from the pools and claims their slots before submitting the ranges. The request owns those slots until Linux publishes `Done` after the kernel TLB flush. The next balloon operation moves the completed ranges onto the list. A rejected request returns its pages to the buddy pools immediately.
