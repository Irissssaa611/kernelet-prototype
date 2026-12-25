# Balloon operations

`balloon.rs` wraps the buddy allocator. A low-watermark refill can take scattered pages from the [balloon lists](balloon/README.md). After an allocation failure, vOSTD first looks for a block that can supply the entire aligned run. It reserves the run before mapping it in batches. Only mapped pages enter the pools.

If another vCPU takes the new run before the caller can allocate it, the caller can request another run. When no full run fits, smaller ranges may still merge with free pages in the buddy pools. A partial transfer or a refill from scattered pages gets one final allocation attempt.

On a Linux reclaim interrupt, an online vCPU takes candidate blocks from the pools and claims their slots.
It atomically deducts the block's pages only if the current free count would stay at or above the low watermark.
Otherwise it returns the block and stops collecting pages for this request.
Ordinary allocations can still use the reserve.

The submitted request owns the slots until Linux publishes `Done` after the kernel TLB flush.
The next balloon operation moves the completed ranges onto the lists.
A rejected request returns its pages to the buddy pools immediately.
