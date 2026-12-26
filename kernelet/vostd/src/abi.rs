// SPDX-License-Identifier: MPL-2.0

//! The image ABI: the only thing that couples the kernelet image to a host.
//!
//! Six `#[repr(C)]` structures, mirrored by `endovisor/kernelet.h`:
//!
//! - [`BootArgs`], what the endovisor tells the kernelet about the machine it
//!   was given;
//! - [`Services`], the host functions the kernelet may call;
//! - [`EntryTable`], the kernelet functions the host may call, exported as the
//!   single symbol `kernelet_entry_table`;
//! - [`VcpuRec`], the record per virtual CPU that both sides write;
//! - [`SpaceRec`], one per address space: its root and its range-lock words;
//! - [`MemStats`], counters of the host's memory paths, for the tests.
//!
//! vOSTD calls no Linux symbol.
//! Everything it needs from the host arrives through [`Services`] and the boot arguments.
//! A GS displacement in [`BootArgs`] lets vOSTD find its [`VcpuRec`] without a service call.

use core::{
    cell::UnsafeCell,
    sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering},
};

/// The interface version shared by the endovisor UAPI and the image ABI.
pub const KLET_VERSION: u64 = include!(concat!(env!("OUT_DIR"), "/klet_version.rs"));

/// The guest execution region responsible for returning a time slice grant.
///
/// The low bit of a nonzero grant identifies its return point.
#[repr(u64)]
pub(crate) enum GrantKind {
    Guard = 0,
    Dispatch = 1,
}

impl GrantKind {
    pub(crate) fn matches(self, grant: u64) -> bool {
        const KIND_MASK: u64 = 1;
        grant != 0 && grant & KIND_MASK == self as u64
    }
}

const KLET_BOOT_STABLE_TSC: u32 = 1 << 0;
const KLET_BOOT_FOUR_LEVEL_PT: u32 = 1 << 1;
const KLET_BOOT_AGENT_XFER: u32 = 1 << 2;
const KLET_BOOT_FLUSH_CURRENT: u32 = 1 << 3;
const KLET_BOOT_IRQ_STACK: u32 = 1 << 4;
const KLET_BOOT_DEFER_TLS: u32 = 1 << 5;
const KLET_BOOT_NO_PKU: u32 = 1 << 6;
const KLET_BOOT_SYSCALL_FRAME: u32 = 1 << 7;
const KLET_BOOT_FIXED_GRANT: u32 = 1 << 8;
const KLET_BOOT_DIRECT_FPU: u32 = 1 << 14;
const KLET_BOOT_BALLOON: u32 = 1 << 15;
const KLET_BOOT_NO_VMA: u32 = 1 << 16;

/// Only for vm_flush. No active space means there is nothing to flush.
pub(crate) const KLET_SPACE_CURRENT: u64 = u64::MAX;

// Return values of the user_run service.
pub(crate) const KLET_RUN_SYSCALL: u64 = 0;
pub(crate) const KLET_RUN_EXCEPTION: u64 = 1;
pub(crate) const KLET_RUN_USER_EVENT: u64 = 2;
pub(crate) const KLET_RUN_KERNEL_EVENT: u64 = 3;

/// What the endovisor tells the kernelet about the machine it was given.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BootArgs {
    /// Must equal [`KLET_VERSION`].
    pub abi_version: u64,
    /// First sandbox physical address, also the base of the metadata array.
    pub grant_base: u64,
    /// Bytes backed at startup, including the permanent metadata array.
    pub grant_initial_bytes: u64,
    /// Address of Linux's descriptor for host PFN zero.
    pub vmemmap_base: u64,
    /// Stride of the host's `struct page` array, in bytes.
    pub sizeof_struct_page: u64,
    /// The base of the host's linear (direct) map: `vaddr = base + paddr`.
    pub linear_map_base: u64,
    /// The number of virtual CPUs the sandbox has.
    pub nr_vcpus: u64,
    /// Displacement of the current vCPU record pointer from Linux's kernel GS base.
    pub gs_vrec: u64,
    /// The size in bytes of a floating-point save area.
    pub fpu_area_size: u64,
    /// Enabled tenant XCR0 components, or zero for FXSAVE.
    pub fpu_mask: u64,
    /// Bits accepted in the MXCSR control register.
    pub mxcsr_mask: u32,
    /// Whether restores need the AMD x87 pointer workaround.
    pub fxsave_leak: u32,
    /// The cycle counter's frequency in kHz, or 0 if the host has no invariant
    /// counter to offer.
    pub tsc_khz: u64,
    /// The sandbox's command line, from KLET_CREATE: what a bootloader's
    /// kernel command line is to a machine.
    pub cmdline_ptr: u64,
    pub cmdline_len: u64,
    /// The bounds of this image's text, as the host sees them. The upcall stub
    /// range-checks the interrupted instruction pointer against them before
    /// returning to it.
    pub image_text_lo: u64,
    pub image_text_hi: u64,
    /// The endovisor's array of [`SpaceRec`], one per space slot.
    pub space_recs: u64,
    /// How many records the array has.
    pub nr_space_recs: u64,
    /// The endovisor's [`MemStats`]: counters of the memory paths, for tests.
    pub mem_stats: u64,
    /// 4, or 5 if the host runs five-level paging: the depth vOSTD's
    /// page-table walk must follow.
    pub pgtable_levels: u64,
    /// Linux's executable read-only user PTE flags, including the special bit.
    pub leaf_mask: u64,
    /// Address and byte length of the immutable per-instance cpio snapshot.
    pub initramfs_ptr: u64,
    pub initramfs_len: u64,
    /// Nanoseconds since the Unix epoch at sandbox boot.
    pub realtime_ns: u64,
    /// TSC value sampled with the host wall clock.
    pub realtime_tsc: u64,
    /// Seed from the host cryptographic RNG, fresh for this instance.
    pub rng_seed: [u8; 32],
    /// Size of the reserved sandbox address range in bytes.
    pub grant_max_bytes: u64,
    /// Address of the shared balloon request and free page count.
    pub balloon_shared: u64,
    /// Linux's `PTE_PFN_MASK`, excluding any host memory encryption bit.
    pub pte_pfn_mask: u64,
    /// Address of four atomic pending IRQ-line words, valid until image teardown.
    pub typed_io_irq_lines: u64,
}

/// The range lock's words per space.
pub const SPACE_LOCK_WORDS: usize = 16;

/// One space's shared record. Mirrors `struct klet_space_rec`.
#[repr(C)]
pub struct SpaceRec {
    /// The physical address of the space's page-table root (Linux's `mm->pgd`).
    pub root_paddr: AtomicU64,
    /// Bumped by every `vm_create` of this slot.
    pub r#gen: AtomicU64,
    /// The range lock's words: the kernelet's, written with compare-and-swap.
    /// Writer bit 63, waiters bit 62, writer-waiting bit 61, the reader count
    /// below.
    pub lock: [AtomicU64; SPACE_LOCK_WORDS],
}

/// Counters of the memory paths, mirroring `struct klet_mem_stats`.
/// vOSTD counts leaf edits, unmap batches, and kernel-copy faults; the
/// endovisor counts user faults and remaining services. Read through
/// [`crate::klet`] for tests only; a kernel proper never needs them.
#[repr(C)]
#[derive(Debug)]
pub struct MemStats {
    pub faults: AtomicU64,
    pub mkwrites: AtomicU64,
    pub reported: AtomicU64,
    pub kernel_faults: AtomicU64,
    pub maps: AtomicU64,
    pub unmaps: AtomicU64,
    pub unmapped: AtomicU64,
    pub protects: AtomicU64,
    pub flushes: AtomicU64,
    pub flush_alls: AtomicU64,
    pub waits: AtomicU64,
    pub wait_sleeps: AtomicU64,
    pub wakes: AtomicU64,
    pub spaces: AtomicU64,
}

/// Operation and operands for `user_access`, matching `struct klet_user_access_op`.
#[expect(dead_code, reason = "Only the endovisor reads the operands")]
#[repr(C, u32)]
#[derive(Clone, Copy)]
pub(crate) enum UserAccessOp {
    Copy(*const u8) = 0,
    Set(u8) = 1,
    AtomicLoad = 2,
    AtomicCmpxchg { old: u32, new: u32 } = 3,
}

/// Sentinel `AccessResult::error_code` distinguishing success from a zero page fault.
pub(crate) const KLET_ACCESS_OK: usize = usize::MAX;

/// Result of one x86 user access, matching `struct klet_access_result`.
#[repr(C)]
pub(crate) struct AccessResult {
    /// Bytes remaining or the word observed by an atomic access.
    pub value: usize,
    /// Hardware page fault error code, or [`KLET_ACCESS_OK`] on success.
    pub error_code: usize,
}

/// The host functions the kernelet may call.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Services {
    /// Must equal [`KLET_VERSION`].
    pub abi_version: u64,
    /// Writes one line of the kernel log: vOSTD's own lines. No trailing
    /// newline.
    pub log_write: unsafe extern "C" fn(ptr: *const u8, len: u64),
    /// Jump target for user entry. Never call this as a Rust or C function.
    /// RDI holds the raw context and RSI the continuation on the guest stack.
    /// The continuation receives the reason in RAX.
    ///
    /// Returns 0 for a system call, 1 for an exception (with `trap_num`,
    /// `error_code` and `fault_addr` filled in), 2 for an interrupt of guest
    /// userspace, or 3 for one pending during guest kernel preparation.
    pub user_run: unsafe extern "C" fn() -> !,
    /// Creates a Linux address space without VMAs. May sleep.
    pub vm_create: unsafe extern "C" fn() -> i64,
    /// Reclaims the tables and drops the host reference. May sleep.
    pub vm_destroy: unsafe extern "C" fn(space: u64) -> i64,
    /// Switches the carrier to the selected address space synchronously.
    pub vm_activate: unsafe extern "C" fn(space: u64) -> i64,
    /// Installs any missing tables down to L1. May sleep.
    /// `test_sleep` is 0 for normal allocation or 1 to delay by
    /// `klet_test_sleep_ms` when `klet_test_hooks=1`.
    pub vm_alloc_page_tables: unsafe extern "C" fn(space: u64, va: u64, test_sleep: u64) -> i64,
    /// Retires empty L1 tables in a range held exclusively by the caller.
    /// May sleep.
    pub vm_free_empty_page_tables: unsafe extern "C" fn(space: u64, start: u64, end: u64) -> i64,
    /// Flushes a range (`len == u64::MAX`: everything) on every processor in
    /// the space's CPU mask, synchronously. Never sleeps.
    pub vm_flush: unsafe extern "C" fn(space: u64, va: u64, len: u64) -> i64,
    /// The range lock's slow path: sleeps unless lock word `stripe` of the
    /// space's record no longer holds `expected`. On a kill it does not return.
    pub vm_wait: unsafe extern "C" fn(space: u64, stripe: u32, expected: u64) -> i64,
    /// Wakes every carrier waiting on the space's lock words. Never sleeps.
    pub vm_wake: unsafe extern "C" fn(space: u64, stripe: u32) -> i64,
    /// Takes a kernelet stack out of the sandbox's pool and returns its lowest
    /// address, or 0. Its size in bytes is in [`VcpuRec::task_stack_size`].
    pub kstack_alloc: unsafe extern "C" fn() -> u64,
    /// Frees a kernelet stack from [`Services::kstack_alloc`].
    pub kstack_free: unsafe extern "C" fn(base: u64),
    /// Starts virtual CPU `id`, which enters the image at `vcpu_entry`.
    pub vcpu_boot: unsafe extern "C" fn(id: u64),
    /// Makes virtual CPU `id` take a KICK virtual interrupt as soon as it can.
    pub vcpu_kick: unsafe extern "C" fn(id: u64),
    /// Sleeps until this vCPU has a pending virtual interrupt, `deadline_ns`
    /// nanoseconds pass (0 means no deadline), or the sandbox is dying.
    pub vcpu_idle: unsafe extern "C" fn(deadline_ns: u64),
    /// Called by a spin lock that has spun for a long time: the holder may be
    /// a vCPU the host has descheduled.
    pub vcpu_on_spin: unsafe extern "C" fn(),
    /// Stops the instance. Never returns.
    pub stop: unsafe extern "C" fn(code: u64) -> !,
    /// Writes console bytes, including any caller-supplied newline.
    /// [`Services::log_write`] writes newline-delimited kernel log records.
    pub console_write: unsafe extern "C" fn(ptr: *const u8, len: u64),
    /// Takes one console input byte, or returns `-EAGAIN` if none is queued.
    pub console_read_byte: unsafe extern "C" fn() -> i64,
    /// Transfers bytes on one of the managed sandbox's nonblocking agent sockets.
    pub agent_xfer: unsafe extern "C" fn(u64, u64, *mut u8, u64) -> i64,
    /// Ends a matching carrier grant.
    ///
    /// A stale identifier has no effect.
    pub slice_yield: unsafe extern "C" fn(u64),
    /// Snapshots both live TLS bases with virtual interrupts masked.
    ///
    /// Returns the FS base and stores the GS base in [`VcpuRec::tls_gs`].
    pub(crate) tls_base: unsafe extern "C" fn() -> u64,
    /// Copies or fills `len` bytes at `addr`, or atomically accesses one aligned `u32`.
    pub(crate) user_access:
        unsafe extern "C" fn(addr: *mut u8, len: usize, op: UserAccessOp) -> AccessResult,
    /// Maps ranges in array order, from high to low addresses within each.
    /// Stops at the first failure and returns the number of pages mapped,
    /// or a negative error if none were mapped. Never sleeps.
    pub(crate) mem_assign: unsafe extern "C" fn(*const MemoryRange, usize) -> i64,
    /// Submits the shared reclaim batch. Zero transfers ownership until Done.
    /// A negative error leaves every page mapped. Never sleeps.
    pub(crate) mem_reclaim: unsafe extern "C" fn() -> i64,
    /// Performs TypedIO operation op with its ABI-defined arguments a0..a3.
    /// Returns a nonnegative operation result or a negative Linux errno.
    /// OPEN_QUEUE and SUBMIT may sleep and require enabled virtual IRQs and no spinlocks.
    /// Other operations do not sleep; pointer arguments must remain live for the call.
    pub(crate) typed_io: unsafe extern "C" fn(u64, u64, u64, u64, u64) -> i64,
}

/// The kernelet functions the host may call.
#[repr(C)]
pub struct EntryTable {
    /// Must equal [`KLET_VERSION`].
    pub abi_version: u64,
    /// Initialises the instance and runs `__ostd_main`, on virtual CPU 0.
    pub kernelet_entry: unsafe extern "C" fn(boot: *const BootArgs, svc: *const Services),
    /// The entry point of virtual CPU `id` (OSTD's application-processor entry).
    pub vcpu_entry: unsafe extern "C" fn(id: u64),
    /// The virtual-interrupt stub. The endovisor points an interrupted
    /// instruction pointer here; the stub is never called.
    pub virq_entry: unsafe extern "C" fn(),
    /// Maximum vCPU count supported by this image.
    pub max_vcpus: u32,
    /// Host facilities required by this image. Bit zero requests a stable TSC.
    pub boot_requirements: u32,
    /// Bounds of the relocated template copied into each carrier.
    pub cpu_local_start: *const u8,
    /// The template ends here, followed by its alignment as a little-endian `u32`.
    pub cpu_local_end: *const u8,
}

// SAFETY: the table is read-only after link time and contains only function
// pointers, template bounds and integers.
unsafe impl Sync for EntryTable {}

/// One virtual CPU's record, embedded in its carrier.
///
/// Any host CPU can post a pending interrupt. Only the guest running on
/// this vCPU updates its preemption word after initialization.
#[repr(C, align(64))]
pub struct VcpuRec {
    /// This vCPU's index.
    pub vcpu_id: u32,
    /// How many vCPUs the sandbox has.
    pub nr_vcpus: u32,
    /// One batch of virtual interrupt handlers is active.
    pub(crate) dispatch: AtomicU32,
    /// OSTD's preemption word: bits 0..30 are the guard count, including spin
    /// locks, bit 31 is `!need_preempt`. A guard does *not* mask this vCPU's
    /// interrupts, exactly as a preemption guard on bare metal does not mask the
    /// processor's: it only forbids the task switch.
    pub preempt_info: UnsafeCell<u32>,
    /// Bit 31 masks delivery explicitly at startup and during upcalls.
    /// Bits 0..30 count outstanding local IRQ guards.
    /// Any nonzero value keeps virtual interrupts masked on this vCPU.
    pub irq_off: UnsafeCell<u32>,
    /// Set when the latest user bases still belong to the carrier.
    pub(crate) tls_live: AtomicU32,
    /// Where the endovisor interrupted the kernelet, for `virq_entry`.
    pub virq_ip: UnsafeCell<u64>,
    /// The address space this vCPU has activated: a space id, or 0 for none.
    /// Published after `vm_activate` switches the carrier's address space.
    /// Checked again by the endovisor on the way to user mode.
    pub space: AtomicU64,
    /// The low bound of the kernelet stack the current OSTD task is on, written
    /// by vOSTD at every task switch. The endovisor will not push an upcall onto
    /// a stack with too little room left.
    pub stack_limit: UnsafeCell<u64>,
    /// A host-issued grant, or zero when inactive.
    ///
    /// Bit zero selects the IRQ dispatch or guard that may return it.
    pub(crate) grant: AtomicU64,
    /// Where an IRQ guard last changed this vCPU from unmasked to masked.
    pub(crate) last_irq_mask: core::sync::atomic::AtomicPtr<core::panic::Location<'static>>,
    /// Remote senders post interrupts on a separate cache line.
    pub pending: AtomicU32,
    /// Undelivered hardware timer samples taken outside guest userspace.
    pub kernel_ticks: AtomicU64,
    /// Undelivered hardware timer samples that interrupted guest userspace.
    pub user_ticks: AtomicU64,
    /// How long the host has kept this vCPU off a processor while it was running
    /// kernelet code. Written by the endovisor.
    pub stolen_ns: UnsafeCell<u64>,
    /// Exclusive upper bound of this carrier's bootstrap and IRQ stack.
    pub(crate) irq_stack_top: usize,
    /// Size in bytes of the bootstrap and IRQ stack.
    pub(crate) irq_stack_size: usize,
    /// Size in bytes of each allocation returned by `kstack_alloc`.
    pub(crate) task_stack_size: usize,
    /// The GS value from the same snapshot as the returned FS value.
    pub(crate) tls_gs: AtomicU64,
}

// SAFETY: every field the kernelet writes belongs to the one virtual CPU that
// owns the record, and every update is a single instruction, so the endovisor —
// the only other party — never sees a torn value. `UnsafeCell` is
// `repr(transparent)`, so the layout the endovisor's C mirror describes is
// unchanged.
unsafe impl Sync for VcpuRec {}

const _: () = {
    assert!(core::mem::offset_of!(Services, typed_io) == 208);
    assert!(core::mem::offset_of!(BootArgs, typed_io_irq_lines) == 256);

    assert!(core::mem::size_of::<UserAccessOp>() == 16);
    assert!(core::mem::size_of::<AccessResult>() == 16);
    assert!(core::mem::offset_of!(AccessResult, value) == 0);
    assert!(core::mem::offset_of!(AccessResult, error_code) == 8);
    assert!(core::mem::offset_of!(VcpuRec, grant) == 48);
    assert!(core::mem::offset_of!(VcpuRec, pending) == 64);
    assert!(core::mem::offset_of!(VcpuRec, irq_stack_top) == 96);
    assert!(core::mem::size_of::<VcpuRec>() == 128);
};

/// Virtual interrupt lines.
pub const VIRQ_TICK: u32 = 1 << 0;
pub const VIRQ_KICK: u32 = 1 << 1;
/// The summary bit for TypedIO device lines.
/// Pending bits reside in the record at BootArgs::typed_io_irq_lines.
pub const VIRQ_LINES: u32 = 1 << 2;
/// Console input is available to read. Delivered to the boot vCPU.
pub const VIRQ_CONSOLE: u32 = 1 << 3;
pub(crate) const VIRQ_BALLOON: u32 = 1 << 4;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(crate) struct MemoryRange {
    pub start: usize,
    pub nr_pages: usize,
}

/// The one symbol the endovisor resolves in the kernelet image.
#[unsafe(no_mangle)]
pub static kernelet_entry_table: EntryTable = EntryTable {
    abi_version: KLET_VERSION,
    kernelet_entry: crate::kernelet_entry,
    vcpu_entry: crate::vcpu_entry,
    virq_entry: crate::vcpu::klet_virq_entry,
    max_vcpus: crate::cpu::MAX_CPUS as u32,
    cpu_local_start: core::ptr::addr_of!(crate::cpu::local::__cpu_local_start),
    cpu_local_end: core::ptr::addr_of!(crate::cpu::local::__cpu_local_end),
    boot_requirements: KLET_BOOT_FOUR_LEVEL_PT
        | KLET_BOOT_AGENT_XFER
        | KLET_BOOT_FLUSH_CURRENT
        | KLET_BOOT_IRQ_STACK
        | KLET_BOOT_DEFER_TLS
        | KLET_BOOT_NO_PKU
        | KLET_BOOT_SYSCALL_FRAME
        | KLET_BOOT_FIXED_GRANT
        | KLET_BOOT_DIRECT_FPU
        | KLET_BOOT_BALLOON
        | KLET_BOOT_NO_VMA
        | if cfg!(feature = "require-stable-tsc") {
            KLET_BOOT_STABLE_TSC
        } else {
            0
        },
};

static SERVICES: AtomicUsize = AtomicUsize::new(0);
static LINEAR_MAP_BASE: AtomicUsize = AtomicUsize::new(0);
static LEAF_MASK: AtomicU64 = AtomicU64::new(0);
static PTE_PFN_MASK: AtomicU64 = AtomicU64::new(0);
static SPACE_RECS: AtomicUsize = AtomicUsize::new(0);
static NR_SPACE_RECS: AtomicUsize = AtomicUsize::new(0);
static MEM_STATS: AtomicUsize = AtomicUsize::new(0);

/// Records the tables handed to [`crate::kernelet_entry`].
///
/// # Safety
///
/// `boot` and `svc` must point to valid tables that outlive the instance.
pub(crate) unsafe fn init_tables(boot: *const BootArgs, svc: *const Services) {
    // SAFETY: The caller guarantees both tables remain valid for the instance.
    let (boot, services) = unsafe { (&*boot, &*svc) };
    assert_eq!(services.abi_version, KLET_VERSION);
    assert_eq!(boot.abi_version, KLET_VERSION);
    LINEAR_MAP_BASE.store(boot.linear_map_base as usize, Ordering::Relaxed);
    LEAF_MASK.store(boot.leaf_mask, Ordering::Relaxed);
    PTE_PFN_MASK.store(boot.pte_pfn_mask, Ordering::Relaxed);
    // The walk is four-level; refuse a five-level host rather than misread it.
    assert_eq!(
        boot.pgtable_levels, 4,
        "the host uses {}-level page tables; this vOSTD walks four",
        boot.pgtable_levels
    );
    SPACE_RECS.store(boot.space_recs as usize, Ordering::Relaxed);
    NR_SPACE_RECS.store(boot.nr_space_recs as usize, Ordering::Relaxed);
    MEM_STATS.store(boot.mem_stats as usize, Ordering::Relaxed);
    // SAFETY: BootArgs retains the aligned pending-line record for the image lifetime.
    unsafe { crate::irq::init_lines(boot.typed_io_irq_lines as usize) };
    SERVICES.store(svc as usize, Ordering::Release);
    // Last: this is what makes the vCPU record reachable.
    crate::vcpu::init_host_offsets(boot);
}

/// The service table.
#[inline]
pub(crate) fn svc() -> &'static Services {
    let ptr = SERVICES.load(Ordering::Acquire);
    debug_assert!(ptr != 0);
    // SAFETY: `init_tables` stored a pointer to a table that outlives us.
    unsafe { &*(ptr as *const Services) }
}

/// The base of the host's linear map.
#[inline]
pub(crate) fn linear_map_base() -> usize {
    LINEAR_MAP_BASE.load(Ordering::Relaxed)
}

/// Returns the host's base flags for a tenant mapping.
#[inline]
pub(crate) fn leaf_mask() -> u64 {
    LEAF_MASK.load(Ordering::Relaxed)
}

/// Returns the host physical address bits in a PTE.
#[inline]
pub(crate) fn pte_pfn_mask() -> u64 {
    PTE_PFN_MASK.load(Ordering::Relaxed)
}

/// The shared record of space `id` (1-based), in the endovisor's memory.
pub(crate) fn space_rec(id: u64) -> &'static SpaceRec {
    let base = SPACE_RECS.load(Ordering::Relaxed);
    let n = NR_SPACE_RECS.load(Ordering::Relaxed);
    assert!(
        base != 0 && id >= 1 && (id as usize) <= n,
        "no record for space {}",
        id
    );
    // SAFETY: the endovisor allocated `n` records at `base` for the instance's
    // lifetime, and every field is atomic.
    unsafe { &*((base as *const SpaceRec).add(id as usize - 1)) }
}

/// The host's memory-path counters, if it publishes them.
pub(crate) fn mem_stats() -> Option<&'static MemStats> {
    let p = MEM_STATS.load(Ordering::Relaxed);
    if p == 0 {
        None
    } else {
        // SAFETY: the endovisor allocated the counters for the instance's
        // lifetime, and every field is atomic.
        Some(unsafe { &*(p as *const MemStats) })
    }
}
