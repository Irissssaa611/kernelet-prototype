# Unbacked ranges

`blocks.rs` groups ranges by the largest aligned power-of-two run each can supply.
For example, pages 1–8 can supply four aligned pages (4–7), even though the range contains eight pages.
A bitmap identifies the nonempty lists so that a caller can find a suitable range without walking the lists while interrupts are disabled.

Each range stores its links and length in its first permanently mapped `MetaSlot`.
For a longer range, the last slot points back to the first.
The two highest `in_list` values mark these boundaries outside the ordinary list ID range.
The busy reference count (zero) keeps unbacked pages out of frame constructors.

Adjacent ranges merge only when they have the same origin. Once backed, pages held since startup enter the allocator through `add_free_memory()`. Pages taken from the allocator for reclaim return through `dealloc()`.
