# Unbacked ranges

`blocks.rs` keeps a doubly linked list in the permanently mapped `MetaSlot` array. Each range stores its links and length in its first slot. For a longer range, the last slot points back to the first. The two highest `in_list` values mark these boundaries outside the ordinary list ID range. The busy reference count (zero) keeps unbacked pages out of frame constructors.

Adjacent ranges merge only when they have the same origin. Once backed, pages held since startup enter the allocator through `add_free_memory()`. Pages taken from the allocator for reclaim return through `dealloc()`.
