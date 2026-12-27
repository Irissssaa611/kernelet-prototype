// SPDX-License-Identifier: MPL-2.0

//! The mem kernel: a kernel proper that exercises vOSTD's `VmSpace`, a tenant
//! address space that is a Linux address space, and measures what it costs.
//!
//! Safe Rust against the OSTD-shaped API, like the other kernels here. What it
//! reads beyond that API comes from `ostd::klet`, vOSTD's
//! instrumentation: counter deltas around each test (Linux faults counted in
//! the endovisor's fault handler, service calls, range-lock waits)
//! and the test hook, which makes `vm_alloc_page_tables` sleep in the host.
//! One image serves every scenario. The sandbox's command line picks one with
//! `mode=`:
//!
//! - `func`: mapped pages need no Linux fault (E2), one tenant fault maps a
//!   whole fault-around window (E2), a protection change leaves the entries
//!   present (E3), a map under a guest guard preserves the current task
//!   (E4), and a `PROT_NONE` entry survives fork and permission restoration
//!   (E10);
//! - `r2`: a host memory service sleeps under a guest spin lock without
//!   switching guest tasks (E5);
//! - `pressure`: the entries survive Linux's reclaim (E7);
//! - `conc`, two virtual CPUs: copies racing with concurrent unmaps, a
//!   contended cursor, and a process that exits under a copy (E8, E11);
//! - `kill`: one carrier of a two-thread process killed from outside while the
//!   other thread keeps faulting in the same space (E11);
//! - `killidle` and `killspin`, two virtual CPUs: vCPU 1's carrier killed from
//!   outside while it is asleep in `vcpu_idle` with nothing to run, or while it
//!   runs a kernel task that loops in kernelet code and calls no service;
//!   either kill must end the sandbox, which vCPU 0's tenant would otherwise
//!   outlive;
//! - `perf`: the costs of first touch, map, protect, copies, fork and munmap
//!   (E6, E9).
//!
//! The E-numbers are the names the tests go by in the Makefile and the logs.
//!
//! Fault-around maps a 64 KiB window under one cursor. Fork uses
//! `cow_copy_pt` and flushes the parent once. Protection changes use
//! `protect_next` followed by one flush.

#![no_std]
#![deny(unsafe_code)]

extern crate alloc;

use alloc::{boxed::Box, sync::Arc, vec, vec::Vec};
use core::{
    ops::Range,
    sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

use align_ext::AlignExt;
use ostd::{
    arch::{
        cpu::context::{CpuException, PageFaultErrorCode, UserContext},
        read_tsc,
    },
    boot::{boot_info, smp::register_ap_entry},
    cpu::{CpuId, PinCurrentCpu, num_cpus},
    klet::{self, MemStats},
    mm::{
        CachePolicy, CursorMut, FallibleVmRead, FallibleVmWrite, FrameAllocOptions, HasPaddr,
        HasSize, PAGE_SIZE, PageFlags, PageProperty, UFrame, Vaddr, VmIo, VmQueriedItem, VmReader,
        VmSpace, VmWriter, frame::allocator, tlb::TlbFlushOp,
    },
    power::{ExitCode, poweroff},
    prelude::*,
    sync::{GuardTransfer, SpinLock},
    task::{
        Task, TaskOptions, disable_preempt,
        scheduler::{
            EnqueueFlags, LocalRunQueue, Scheduler, UpdateFlags, enable_preemption_on_cpu,
            info::CommonSchedInfo, inject_scheduler,
        },
    },
    user::{DummyUserHooks, ReturnReason, UserContextApi, UserMode},
    util::id_set::Id,
};

// ---------------------------------------------------------------------------
// Layout of the tenant's address space
// ---------------------------------------------------------------------------

const TEXT: Vaddr = 0x0040_0000;
const ENTRY: Vaddr = 0x0040_1000;
const RESULTS: Vaddr = 0x1000_0000;
const RESULT_PAGES: usize = 2;
const REGION_A: Vaddr = 0x2000_0000;
const REGION_F: Vaddr = 0x3000_0000;
const REGION_P: Vaddr = 0x4000_0000;
const REGION_Q: Vaddr = 0x5000_0000;
const REGION_W: Vaddr = 0x7000_0000;
const REGION_BIG: Vaddr = 0x1_0000_0000;
const PAGES_PER_L1: usize = (2 << 20) / PAGE_SIZE;

const SYS_REPORT: usize = 3100;
const SYS_CHECKPOINT: usize = 3101;
const SYS_REWIND: usize = 3102;

const CMD_TOUCH_READ: u64 = 1;
const CMD_TOUCH_WRITE: u64 = 2;
const CMD_CHECK: u64 = 3;
const CMD_SPIN: u64 = 4;
const CMD_READ_ONE: u64 = 5;
const CMD_WRITE_ONE: u64 = 6;
const CMD_COUNT: u64 = 7;

/// The rewind check's tally (E11, `make mem-kill`): checkpoints the tenant
/// made, and how many of them found its register and memory counts apart.
static CHECKPOINTS: AtomicU64 = AtomicU64::new(0);
static REWINDS: AtomicU64 = AtomicU64::new(0);

const SIGNAL_MARKER: usize = 0x5160_5160;

fn rw() -> PageProperty {
    PageProperty::new_user(PageFlags::RW, CachePolicy::Writeback)
}

// ---------------------------------------------------------------------------
// The command line
// ---------------------------------------------------------------------------

fn arg(key: &str) -> Option<&'static str> {
    let line: &'static str = &boot_info().kernel_cmdline;
    line.split_whitespace()
        .find_map(|t| t.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
}

fn arg_u64(key: &str, default: u64) -> u64 {
    arg(key).and_then(|v| v.parse().ok()).unwrap_or(default)
}

// ---------------------------------------------------------------------------
// A pinned FIFO scheduler, which counts task switches per virtual CPU
// ---------------------------------------------------------------------------

struct TaskInfo {
    pin: Option<u32>,
}

static SWITCHES: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

fn switches(v: usize) -> u64 {
    SWITCHES[v].load(Ordering::Relaxed)
}

struct PinScheduler {
    rq: Vec<SpinLock<PinRunQueue>>,
}

struct PinRunQueue {
    vcpu: usize,
    queue: Vec<Arc<Task>>,
    current: Option<Arc<Task>>,
    slice: u32,
}

impl Scheduler<Task> for PinScheduler {
    fn enqueue(&self, runnable: Arc<Task>, flags: EnqueueFlags) -> Option<CpuId> {
        let wanted = match runnable
            .data()
            .downcast_ref::<TaskInfo>()
            .and_then(|i| i.pin)
        {
            Some(v) => CpuId::new(v.min(num_cpus() as u32 - 1)),
            None => CpuId::current_racy(),
        };
        let (still_queued, target) = match runnable.cpu().set_if_is_none(wanted) {
            Ok(()) => (false, wanted),
            Err(other) => {
                debug_assert!(flags != EnqueueFlags::Spawn);
                (true, other)
            }
        };
        let mut rq = self.rq[target.as_usize()].disable_irq().lock();
        if still_queued && runnable.cpu().set_if_is_none(target).is_err() {
            return None;
        }
        let idle = rq.current.is_none();
        rq.queue.push(runnable);
        drop(rq);
        if idle && target != CpuId::current_racy() {
            Some(target)
        } else {
            None
        }
    }

    fn local_rq_with(&self, f: &mut dyn FnMut(&dyn LocalRunQueue<Task>)) {
        let guard = disable_preempt();
        let rq = self.rq[guard.current_cpu().as_usize()].disable_irq().lock();
        f(&*rq);
    }

    fn mut_local_rq_with(&self, f: &mut dyn FnMut(&mut dyn LocalRunQueue<Task>)) {
        let guard = disable_preempt();
        let mut rq = self.rq[guard.current_cpu().as_usize()].disable_irq().lock();
        f(&mut *rq);
    }
}

impl LocalRunQueue<Task> for PinRunQueue {
    fn current(&self) -> Option<&Arc<Task>> {
        self.current.as_ref()
    }

    fn update_current(&mut self, flags: UpdateFlags) -> bool {
        match flags {
            UpdateFlags::Tick => {
                if self.current.is_none() {
                    return !self.queue.is_empty();
                }
                if self.slice > 0 {
                    self.slice -= 1;
                }
                self.slice == 0 && !self.queue.is_empty()
            }
            _ => !self.queue.is_empty(),
        }
    }

    fn try_pick_next(&mut self) -> Option<&Arc<Task>> {
        if self.queue.is_empty() {
            return None;
        }
        let next = self.queue.remove(0);
        if let Some(prev) = self.current.replace(next) {
            self.queue.push(prev);
        }
        self.slice = 5;
        SWITCHES[self.vcpu].fetch_add(1, Ordering::Relaxed);
        self.current.as_ref()
    }

    fn dequeue_current(&mut self) -> Option<Arc<Task>> {
        self.current.take().inspect(|t| t.cpu().set_to_none())
    }
}

fn spawn<F: FnOnce() + Send + 'static>(pin: u32, f: F) {
    let task = TaskOptions::new(f)
        .data(TaskInfo { pin: Some(pin) })
        .build()
        .unwrap();
    Arc::new(task).start();
}

// ---------------------------------------------------------------------------
// Statistics
// ---------------------------------------------------------------------------

fn report(name: &str, samples: &mut [u64]) {
    if samples.is_empty() {
        println!("MEM-PERF {} n=0", name);
        return;
    }
    samples.sort_unstable();
    let n = samples.len();
    let med = samples[n / 2];
    let p99 = samples[((n * 99) / 100).min(n - 1)];
    println!(
        "MEM-PERF {} n={} median={} p99={} min={} max={}",
        name,
        n,
        med,
        p99,
        samples[0],
        samples[n - 1]
    );
}

fn stats() -> MemStats {
    klet::mem_stats()
}

fn faults(d: &MemStats) -> u64 {
    d.faults + d.mkwrites
}

static FAILED: AtomicBool = AtomicBool::new(false);

fn expect(name: &str, ok: bool, detail: core::fmt::Arguments) {
    println!(
        "MEM-CHECK {} {} {}",
        if ok { "ok" } else { "FAIL" },
        name,
        detail
    );
    if !ok {
        FAILED.store(true, Ordering::Relaxed);
    }
}

// ---------------------------------------------------------------------------
// Frames and cursors
// ---------------------------------------------------------------------------

fn new_frames(n: usize) -> Vec<UFrame> {
    (0..n)
        .map(|_| FrameAllocOptions::new().alloc_frame().unwrap().into())
        .collect()
}

fn map_frames(space: &VmSpace, base: Vaddr, frames: &[UFrame], prop: PageProperty) {
    let guard = disable_preempt();
    let mut c = space
        .cursor_mut(&guard, &(base..base + frames.len() * PAGE_SIZE))
        .unwrap();
    for f in frames {
        c.map(f.clone(), prop);
    }
}

fn unmap_pages(space: &VmSpace, base: Vaddr, n: usize) -> usize {
    let guard = disable_preempt();
    let mut c = space
        .cursor_mut(&guard, &(base..base + n * PAGE_SIZE))
        .unwrap();
    c.unmap(n * PAGE_SIZE)
}

fn page_flags(space: &VmSpace, va: Vaddr) -> PageFlags {
    let guard = disable_preempt();
    let mut cursor = space.cursor(&guard, &(va..va + PAGE_SIZE)).unwrap();
    cursor.query().unwrap().1.unwrap().prop().flags
}

/// `protect_next` over every mapped page of the range, then one flush, which
/// is how the tree's `mprotect` does it.
fn protect_pages(
    space: &VmSpace,
    base: Vaddr,
    n: usize,
    mut op: impl FnMut(&mut PageFlags, &mut CachePolicy),
) -> usize {
    let guard = disable_preempt();
    let end = base + n * PAGE_SIZE;
    let mut c = space.cursor_mut(&guard, &(base..end)).unwrap();
    let mut done = 0;
    while c.protect_next(end - c.virt_addr(), &mut op).is_some() {
        done += 1;
    }
    c.flusher()
        .issue_tlb_flush(TlbFlushOp::for_range(base..end));
    c.flusher().dispatch_tlb_flush();
    c.flusher().sync_tlb_flush();
    done
}

/// Writes `seed + i` at offsets 0, 2048 and 4088 of frame i, as the tenant's
/// touch-write does.
fn fill_frames(frames: &[UFrame], seed: u64) {
    for (i, f) in frames.iter().enumerate() {
        let v = (seed + i as u64).to_le_bytes();
        for off in [0, 2048, 4088] {
            f.write_bytes(off, &v).unwrap();
        }
    }
}

// ---------------------------------------------------------------------------
// The tenant
// ---------------------------------------------------------------------------

/// What the kernel proper does with a page fault of the tenant's.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    /// Unexpected: fail.
    Fatal,
    /// Map fresh frames over the 64 KiB window around the fault, under one
    /// cursor, as the tree's fault-around does.
    FaultAround,
    /// A write to a read-only page: make it writable again and flush it.
    MakeWritable,
    /// The kernel proper's own permission check says no: deliver the signal,
    /// which here means stepping over the 3-byte load and marking rax.
    Signal,
}

struct Tenant {
    um: UserMode,
    space: Arc<VmSpace>,
    policy: Policy,
    handled: u64,
    signals: u64,
}

impl Tenant {
    fn new(space: Arc<VmSpace>) -> Self {
        let mut ctx = UserContext::default();
        ctx.set_instruction_pointer(ENTRY);
        Self {
            um: UserMode::new(ctx),
            space,
            policy: Policy::Fatal,
            handled: 0,
            signals: 0,
        }
    }

    fn run(&mut self, cmd: u64, base: Vaddr, n: usize, arg: u64, results: Vaddr) -> u64 {
        {
            let ctx = self.um.context_mut();
            ctx.set_rdi(cmd as usize);
            ctx.set_rsi(base);
            ctx.set_rdx(n);
            ctx.set_r8(arg as usize);
            ctx.set_r9(results);
        }
        loop {
            self.space.activate(&ostd::irq::disable_local());
            let mut fault = false;
            self.um.loop_with_until(&DummyUserHooks, |_, reason, _| {
                fault = reason == ReturnReason::UserException;
                reason != ReturnReason::KernelEvent
            });
            if fault {
                self.on_exception();
                continue;
            }
            let ctx = self.um.context_mut();
            if ctx.rax() == SYS_REPORT {
                ctx.set_rax(0);
                return ctx.rdi() as u64;
            }
            if ctx.rax() == SYS_CHECKPOINT {
                ctx.set_rax(0);
                let n = CHECKPOINTS.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 500 == 0 {
                    println!(
                        "MEM-REWIND checkpoints={} rewinds={}",
                        n,
                        REWINDS.load(Ordering::Relaxed)
                    );
                }
                continue;
            }
            if ctx.rax() == SYS_REWIND {
                let (reg, mem) = (ctx.rdi(), ctx.rsi());
                ctx.set_rax(0);
                REWINDS.fetch_add(1, Ordering::Relaxed);
                expect(
                    "E11 rewind: the tenant's register count kept up with its memory count",
                    false,
                    format_args!(
                        "(register {}, memory {}: its registers were put back)",
                        reg, mem
                    ),
                );
                continue;
            }
            println!("MEM: unexpected system call {}", ctx.rax());
            poweroff(ExitCode::Failure);
        }
    }

    fn on_exception(&mut self) {
        let ctx = self.um.context_mut();
        let Some(CpuException::PageFault(info)) = ctx.take_exception() else {
            println!("MEM: unexpected exception at {:#x}", ctx.rip());
            poweroff(ExitCode::Failure);
        };
        self.handled += 1;
        let addr = info.addr.align_down(PAGE_SIZE);
        match self.policy {
            Policy::FaultAround => {
                let window = addr.align_down(16 * PAGE_SIZE);
                let guard = disable_preempt();
                let mut c = self
                    .space
                    .cursor_mut(&guard, &(window..window + 16 * PAGE_SIZE))
                    .unwrap();
                for i in 0..16 {
                    let va = window + i * PAGE_SIZE;
                    c.jump(va).unwrap();
                    if c.query().unwrap().1.is_none() {
                        c.jump(va).unwrap();
                        let f: UFrame = FrameAllocOptions::new().alloc_frame().unwrap().into();
                        c.map(f, rw());
                    }
                }
            }
            Policy::MakeWritable => {
                let guard = disable_preempt();
                let mut c = self
                    .space
                    .cursor_mut(&guard, &(addr..addr + PAGE_SIZE))
                    .unwrap();
                c.protect_next(PAGE_SIZE, |f, _| *f |= PageFlags::W);
                c.flusher().issue_tlb_flush(TlbFlushOp::for_single(addr));
                c.flusher().dispatch_tlb_flush();
            }
            Policy::Signal => {
                // The tree's handler queries the slot and finds the mapping
                // without read permission: that is the tenant's SIGSEGV.
                let guard = disable_preempt();
                let mut c = self
                    .space
                    .cursor(&guard, &(addr..addr + PAGE_SIZE))
                    .unwrap();
                let denied = match c.query().unwrap().1 {
                    Some(VmQueriedItem::MappedRam { prop, .. }) => {
                        !prop.flags.contains(PageFlags::R)
                    }
                    _ => false,
                };
                drop(c);
                drop(guard);
                if !denied {
                    println!("MEM: a fault at {:#x} that the policy cannot explain", addr);
                    poweroff(ExitCode::Failure);
                }
                self.signals += 1;
                let ctx = self.um.context_mut();
                ctx.set_rip(ctx.rip() + 3);
                ctx.set_rax(SIGNAL_MARKER);
            }
            Policy::Fatal => {
                let seen = {
                    let guard = disable_preempt();
                    let mut c = self
                        .space
                        .cursor(&guard, &(addr..addr + PAGE_SIZE))
                        .unwrap();
                    match c.query().unwrap().1 {
                        Some(VmQueriedItem::MappedRam { frame, prop }) => {
                            alloc::format!("mapped to {:#x} {:?}", frame.paddr(), prop.flags)
                        }
                        _ => alloc::string::String::from("not mapped"),
                    }
                };
                println!(
                    "MEM: unexpected page fault at {:#x} (error {:#x}); vOSTD's walk of this space: {}",
                    info.addr,
                    info.error_code.bits(),
                    seen
                );
                poweroff(ExitCode::Failure);
            }
        }
    }

    fn results(&self, n: usize) -> Vec<u64> {
        let mut bytes = vec![0u8; n * 8];
        let mut r = self.space.reader(RESULTS, n * 8).unwrap();
        r.read_fallible(&mut VmWriter::from(&mut bytes[..]))
            .unwrap();
        bytes
            .as_chunks::<8>()
            .0
            .iter()
            .map(|c| u64::from_le_bytes(*c))
            .collect()
    }
}

/// A space with the program and the results pages mapped, and a tenant in it
/// that has run once, so that its text and results pages are warm in the TLB
/// and the caches before anything is counted.
fn new_tenant() -> Tenant {
    let program = include_bytes!("../mem");
    let npages = program.len().align_up(PAGE_SIZE) / PAGE_SIZE;
    let text = new_frames(npages);
    for (i, f) in text.iter().enumerate() {
        let lo = i * PAGE_SIZE;
        let hi = (lo + PAGE_SIZE).min(program.len());
        f.write_bytes(0, &program[lo..hi]).unwrap();
    }
    let space = Arc::new(VmSpace::new());
    map_frames(
        &space,
        TEXT,
        &text,
        PageProperty::new_user(PageFlags::RX, CachePolicy::Writeback),
    );
    map_frames(&space, RESULTS, &new_frames(RESULT_PAGES), rw());
    let mut t = Tenant::new(space);
    t.run(CMD_TOUCH_WRITE, RESULTS, RESULT_PAGES, 0, 0);
    t
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

#[ostd::main]
pub fn main() {
    let rq = (0..num_cpus())
        .map(|v| {
            SpinLock::new(PinRunQueue {
                vcpu: v,
                queue: Vec::new(),
                current: None,
                slice: 5,
            })
        })
        .collect();
    inject_scheduler(Box::leak(Box::new(PinScheduler { rq })) as &dyn Scheduler<Task>);
    register_ap_entry(ap_main);

    let mode = arg("mode").unwrap_or("func");
    println!(
        "MEM-CONF mode={} vcpus={} grant_frames_in_use={}",
        mode,
        num_cpus(),
        stats().frames_in_use
    );
    match mode {
        "func" => spawn(0, || {
            func_main();
            finish();
        }),
        "r2" => spawn(0, r2_main),
        "perf" => spawn(0, || {
            perf_main();
            finish();
        }),
        "balloon" => spawn(0, || {
            balloon_main();
            finish();
        }),
        "pressure" => spawn(0, || {
            pressure_main();
            finish();
        }),
        "conc" => {
            // Concurrent unmaps leave a hole until the mapping thread refills it.
            ostd::mm::fault::inject_user_page_fault_handler(|_| Err(()));
            conc_spawn();
        }
        "kill" => {
            spawn(1, kill_victim);
            spawn(0, kill_survivor);
        }
        "killidle" => spawn(0, || kill_outlive("idle")),
        "killspin" => {
            spawn(1, kill_spinner);
            spawn(0, || kill_outlive("spin"));
        }
        other => {
            println!("MEM: unknown mode {}", other);
            poweroff(ExitCode::Failure);
        }
    }
    enable_preemption_on_cpu();
}

fn ap_main() {
    enable_preemption_on_cpu();
    if arg("mode") == Some("conc") {
        // The BSP queues a task for this CPU before its bootstrap callback returns.
        while !AP_TASK_QUEUED.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        drop(ostd::irq::disable_local());
        ostd::task::scheduler::might_preempt();
    }
    AP_UP.store(true, Ordering::Release);
}

/// Set once the application processor, vCPU 1, has started.
static AP_UP: AtomicBool = AtomicBool::new(false);
static AP_TASK_QUEUED: AtomicBool = AtomicBool::new(false);

fn finish() {
    let failed = FAILED.load(Ordering::Relaxed);
    println!(
        "MEM-DONE {} frames_in_use={}",
        if failed { "FAIL" } else { "ok" },
        stats().frames_in_use
    );
    poweroff(if failed {
        ExitCode::Failure
    } else {
        ExitCode::Success
    });
}

// ---------------------------------------------------------------------------
// func: E2, E3, E4, E10
// ---------------------------------------------------------------------------

// Force recovery without entering the guest fault handler.
#[inline(never)]
fn check_short_stack_copy(space: &VmSpace, next: usize) {
    let mut padding = [0u8; 16 * 1024];
    let mut src = space.reader(next - 8, 32).unwrap();
    let mut dst = space.writer(next - PAGE_SIZE, 32).unwrap();
    assert_eq!(
        src.read_fallible(&mut dst),
        Err((ostd::Error::PageFault, 8))
    );
    assert_eq!((src.remain(), dst.avail()), (24, 24));

    let mut out = space.writer(next - 4, 8).unwrap();
    let mut data = VmReader::from(&[1u8; 8][..]);
    assert_eq!(
        out.write_fallible(&mut data),
        Err((ostd::Error::PageFault, 4))
    );
    assert_eq!((data.remain(), out.avail()), (4, 4));
    let missing = space.reader(next, 4).unwrap();
    assert_eq!(missing.atomic_load::<u32>(), Err(ostd::Error::PageFault));
    core::hint::black_box(&mut padding);
}

/// Exercise the user-copy fault contract used by Asterinas page-backed files.
fn check_lazy_copy(space: &Arc<VmSpace>) {
    struct PageTag(Arc<AtomicUsize>);

    ostd::impl_untyped_frame_meta_for!(PageTag);

    impl Drop for PageTag {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    static PENDING: SpinLock<Option<(Arc<VmSpace>, UFrame)>> = SpinLock::new(None);
    static LAST_FAULT: SpinLock<Option<(Vaddr, PageFaultErrorCode)>> = SpinLock::new(None);
    const PAGE: usize = REGION_F;
    const NEXT: usize = PAGE + PAGE_SIZE;
    const READ: PageFaultErrorCode = PageFaultErrorCode::from_bits_truncate(0);

    ostd::mm::fault::inject_user_page_fault_handler(|exception| {
        let CpuException::PageFault(fault) = exception else {
            return Err(());
        };
        *LAST_FAULT.lock() = Some((fault.addr, fault.error_code));
        if fault.addr != NEXT && fault.addr != NEXT - 4 {
            return Err(());
        }
        let (space, frame) = PENDING.lock().take().ok_or(())?;
        assert_eq!(fault.error_code, PageFaultErrorCode::WRITE);
        if fault.addr == NEXT - 4 {
            // A nested fixup must leave the outer fault's retry state intact.
            let missing = space.reader(NEXT, 4).unwrap();
            assert_eq!(missing.atomic_load::<u32>(), Err(ostd::Error::PageFault));
            assert_eq!(LAST_FAULT.lock().take(), Some((NEXT, READ)));
        }
        map_frames(&space, fault.addr & !(PAGE_SIZE - 1), &[frame], rw());
        Ok(())
    });

    let drops = Arc::new(AtomicUsize::new(0));
    let page = FrameAllocOptions::new()
        .alloc_frame_with(PageTag(drops.clone()))
        .unwrap();
    assert!(Arc::ptr_eq(&page.clone().meta().0, &drops));
    *PENDING.lock() = Some((space.clone(), page.into()));
    space.activate(&ostd::irq::disable_local());

    let mut before = stats().kernel_faults;
    let read = Some((NEXT, READ));
    let write = Some((NEXT, PageFaultErrorCode::WRITE));
    let mut check_faults = |expected, last| {
        let now = stats().kernel_faults;
        assert_eq!(now - before, expected);
        assert_eq!(LAST_FAULT.lock().take(), last);
        before = now;
    };
    // Only the first four bytes are in the page our handler will map.
    let mut writer = space.writer(NEXT - 4, 8).unwrap();
    let payload = [1, 2, 3, 4, 5, 6, 7, 8];
    let mut reader = VmReader::from(&payload[..]);
    // With preemption disabled the handler can still map the first page.
    // The second page has no backing frame, so the copy stops halfway.
    {
        let _guard = disable_preempt();
        assert_eq!(
            writer.write_fallible(&mut reader),
            Err((ostd::Error::PageFault, 4))
        );
    }
    check_faults(3, write); // First write, nested read, second write.
    assert_eq!((reader.remain(), writer.avail()), (4, 4));

    // While IRQs are masked these reads require no sleeping host service.
    let (mapped, word) = space.reader_writer(NEXT - 4, 4).unwrap();
    let missing = space.reader(NEXT, 4).unwrap();
    let outer = ostd::irq::disable_local();
    let inner = ostd::irq::disable_local();
    drop(outer);
    assert_eq!(
        mapped.atomic_load::<u32>(),
        Ok(u32::from_ne_bytes([1, 2, 3, 4]))
    );
    drop(inner);

    let mut original = ostd::irq::disable_local();
    let transferred = original.transfer_to();
    drop(transferred);
    assert_eq!(missing.atomic_load::<u32>(), Err(ostd::Error::PageFault));
    drop(original);
    check_faults(1, read);

    let mut reader = space.reader(NEXT - 4, 8).unwrap();
    let mut data = [0xff; 8];
    let result = reader.read_fallible(&mut VmWriter::from(&mut data[..]));
    assert_eq!(result, Err((ostd::Error::PageFault, 4)));
    assert_eq!(data, [1, 2, 3, 4, 0xff, 0xff, 0xff, 0xff]);
    assert_eq!(reader.remain(), 4);
    check_faults(1, read);

    // With two user addresses, a read fault must name the source.
    let mut dst = space.writer(PAGE, 4).unwrap();
    assert_eq!(
        reader.read_fallible(&mut dst),
        Err((ostd::Error::PageFault, 0))
    );
    assert_eq!((reader.remain(), dst.avail()), (4, 4));
    check_faults(1, read);

    let mut byte = space.writer(NEXT - 1, 2).unwrap();
    assert_eq!(byte.fill_zeros(1), Ok(1));
    assert_eq!(
        mapped.atomic_load::<u32>(),
        Ok(u32::from_ne_bytes([1, 2, 3, 0]))
    );
    assert_eq!(byte.fill_zeros(1), Err((ostd::Error::PageFault, 0)));
    assert_eq!(byte.avail(), 1);
    check_faults(1, write);

    let mut zero = space.writer(NEXT - 4, 8).unwrap();
    assert_eq!(zero.fill_zeros(8), Err((ostd::Error::PageFault, 4)));
    assert_eq!(zero.avail(), 4);
    check_faults(1, write);
    assert_eq!(mapped.atomic_load::<u32>(), Ok(0));

    // Fault on either word of the short-copy loop, on both loads and stores.
    for prefix in [8, 16] {
        let mut src = space.reader(NEXT - prefix, 32).unwrap();
        let mut dst = space.writer(PAGE, 32).unwrap();
        assert_eq!(
            src.read_fallible(&mut dst),
            Err((ostd::Error::PageFault, prefix))
        );
        check_faults(1, read);
        let mut src = space.reader(PAGE, 32).unwrap();
        let mut dst = space.writer(NEXT - prefix, 32).unwrap();
        assert_eq!(
            dst.write_fallible(&mut src),
            Err((ostd::Error::PageFault, prefix))
        );
        check_faults(1, write);
    }

    assert_eq!(
        word.atomic_compare_exchange(&mapped, 0u32, 1),
        Ok((0, true))
    );
    assert_eq!(
        word.atomic_compare_exchange(&mapped, 0u32, 2),
        Ok((1, false))
    );
    assert_eq!(protect_pages(space, PAGE, 1, |f, _| *f -= PageFlags::W), 1);
    assert_eq!(
        word.atomic_compare_exchange(&mapped, 1u32, 2),
        Err(ostd::Error::PageFault)
    );
    let protection = PageFaultErrorCode::PRESENT | PageFaultErrorCode::WRITE;
    check_faults(1, Some((NEXT - 4, protection)));
    assert_eq!(mapped.atomic_load::<u32>(), Ok(1));

    assert_eq!(drops.load(Ordering::Relaxed), 0);
    assert_eq!(unmap_pages(space, PAGE, 1), 1);

    // Resume a copy after the first four bytes have already been stored.
    map_frames(space, PAGE, &new_frames(1), rw());
    *PENDING.lock() = Some((
        space.clone(),
        FrameAllocOptions::new().alloc_frame().unwrap().into(),
    ));
    check_short_stack_copy(space, NEXT);
    check_faults(3, None);
    assert!(PENDING.lock().is_some());
    // With room again, the same write can supply the page and retry.
    let mut writer = space.writer(NEXT - 4, 8).unwrap();
    let mut reader = VmReader::from(&payload[..]);
    assert_eq!(writer.write_fallible(&mut reader), Ok(8));
    check_faults(1, write);
    assert!(PENDING.lock().is_none());
    assert_eq!((reader.remain(), writer.avail()), (0, 0));
    for (addr, bytes) in [(NEXT - 4, [1, 2, 3, 4]), (NEXT, [5, 6, 7, 8])] {
        let mapped = space.reader(addr, 4).unwrap();
        assert_eq!(mapped.atomic_load::<u32>(), Ok(u32::from_ne_bytes(bytes)));
    }
    assert_eq!(unmap_pages(space, PAGE, 2), 2);

    // A long string operation must report the entire completed prefix.
    const PREFIX: usize = 64 * 1024;
    map_frames(space, PAGE, &new_frames(PREFIX / PAGE_SIZE), rw());
    let mut long = space.writer(PAGE, PREFIX + 1).unwrap();
    assert_eq!(
        long.fill_zeros(PREFIX + 1),
        Err((ostd::Error::PageFault, PREFIX))
    );
    assert_eq!(long.avail(), 1);
    check_faults(1, Some((PAGE + PREFIX, PageFaultErrorCode::WRITE)));
    assert_eq!(
        unmap_pages(space, PAGE, PREFIX / PAGE_SIZE),
        PREFIX / PAGE_SIZE
    );
    expect(
        "lazy user copy preserves partial progress and page metadata",
        drops.load(Ordering::Relaxed) == 1,
        format_args!("metadata drops={}", drops.load(Ordering::Relaxed)),
    );
}

/// A guest preemption guard pins the task, but an IRQ can replace the
/// vCPU's last reference to the active space while the task issues flushes.
fn check_irq_activation(restore: &Arc<VmSpace>) {
    static SWITCHED: AtomicBool = AtomicBool::new(false);

    let temporary = Arc::new(VmSpace::new());
    let old = Arc::downgrade(&temporary);
    let next = Arc::downgrade(restore);
    let _pin = disable_preempt();
    temporary.activate(&ostd::irq::disable_local());
    drop(temporary);
    assert_eq!(old.strong_count(), 1);

    let before = stats();
    TlbFlushOp::for_all().perform_on_current();
    ostd::timer::register_callback_on_cpu(move || {
        if !SWITCHED.load(Ordering::Relaxed) {
            let space = next.upgrade().unwrap();
            space.activate(&ostd::irq::disable_local());
            // A synchronous fixup on the IRQ stack must preserve the callback.
            let missing = space.reader(REGION_F, 4).unwrap();
            assert_eq!(missing.atomic_load::<u32>(), Err(ostd::Error::PageFault));
            SWITCHED.store(true, Ordering::Release);
        }
    });
    let start = read_tsc();
    let timeout = ostd::time::tsc_khz().max(1_000_000) * 100;
    let mut ranges = 0;
    while !SWITCHED.load(Ordering::Acquire) && read_tsc().wrapping_sub(start) < timeout {
        TlbFlushOp::for_single(REGION_A).perform_on_current();
        ranges += 1;
        // Give the watch timer guest instructions to interrupt between
        // services. It cannot inject an upcall while the host is flushing.
        for _ in 0..64 {
            core::hint::spin_loop();
        }
    }
    TlbFlushOp::for_single(REGION_A).perform_on_current();
    let delta = stats().since(&before);
    expect(
        "IRQ replaces the active space under a preemption guard",
        SWITCHED.load(Ordering::Acquire)
            && old.strong_count() == 0
            && restore.reader(REGION_A, 1).is_ok()
            && delta.flush_alls == 1
            && delta.flushes == ranges + 1,
        format_args!("full={} ranges={}", delta.flush_alls, delta.flushes),
    );
}

/// The single-vCPU fixture grants 4 MiB, including 16 pages of metadata.
fn check_grant() {
    let total = allocator::total_frames();
    assert_eq!(total, 1008);
    let options = FrameAllocOptions::new();
    let before = allocator::frames_in_use();
    assert!(options.alloc_segment(0).is_err());
    assert!(options.alloc_segment(usize::MAX).is_err());
    assert!(options.alloc_segment(total + 1).is_err());
    assert_eq!(allocator::frames_in_use(), before);

    check_frame_references(&options);
    check_heap_growth(total);
    check_unmap_at_exhaustion(&options, total);
}

fn check_frame_references(options: &FrameAllocOptions) {
    use ostd::mm::Frame;

    let before = allocator::frames_in_use();
    let frame = options.alloc_frame().unwrap();
    assert_eq!(allocator::frames_in_use(), before + 1);
    drop(frame);
    assert_eq!(allocator::frames_in_use(), before);

    let segment = options.alloc_segment(3).unwrap();
    let start = segment.paddr();
    segment.write_bytes(PAGE_SIZE - 2, &[1, 2, 3, 4]).unwrap();
    let mut bytes = [0; 4];
    segment.read_bytes(PAGE_SIZE - 2, &mut bytes).unwrap();
    assert_eq!(bytes, [1, 2, 3, 4]);
    for (i, frame) in segment.into_iter().enumerate() {
        assert_eq!(frame.paddr(), start + i * PAGE_SIZE);
        let reference = Frame::from_in_use(frame.paddr()).unwrap();
        assert_eq!(reference.reference_count(), 2);
    }
    assert!(Frame::from_in_use(start).is_err());
    assert_eq!(allocator::frames_in_use(), before);

    // A live reference in the middle separates two reclaimable runs.
    let segment = options.alloc_segment(8).unwrap();
    let middle = Frame::from_in_use(segment.paddr() + 3 * PAGE_SIZE).unwrap();
    drop(segment);
    assert_eq!(middle.reference_count(), 1);
    assert_eq!(allocator::frames_in_use(), before + 1);
    drop(middle);
    assert_eq!(allocator::frames_in_use(), before);
}

fn check_heap_growth(total: usize) {
    let before = allocator::frames_in_use();
    let mut buf = core::hint::black_box(vec![0u8; 3 * PAGE_SIZE]);
    assert!(buf.iter().all(|&byte| byte == 0));
    assert_eq!(allocator::frames_in_use(), before + 3);
    buf[0] = 42;
    assert!(buf.try_reserve_exact(total * PAGE_SIZE).is_err());
    assert_eq!(buf[0], 42);
    drop(buf);
    assert_eq!(allocator::frames_in_use(), before);
}

fn check_unmap_at_exhaustion(options: &FrameAllocOptions, total: usize) {
    // Leave more than one batch of frames reachable only through PTEs.
    // Unmapping them must still work when the heap cannot grow.
    const MAPPED: usize = 67;
    let space = VmSpace::new();
    let mut held = Vec::with_capacity(total);
    map_frames(&space, REGION_A, &new_frames(MAPPED), rw());
    let before = allocator::frames_in_use();
    while let Ok(frame) = options.alloc_frame() {
        held.push(frame);
    }
    let full = allocator::frames_in_use();
    assert_eq!(full, before + held.len());
    let mut heap = Vec::<u8>::new();
    assert!(heap.try_reserve_exact(PAGE_SIZE).is_err());
    assert_eq!(unmap_pages(&space, REGION_A, MAPPED), MAPPED);
    assert_eq!(allocator::frames_in_use(), full - MAPPED);
    heap.try_reserve_exact(PAGE_SIZE).unwrap();
    drop(heap);
    held.clear();
    assert_eq!(allocator::frames_in_use(), before - MAPPED);
    drop(held);
    expect(
        "shared grant exhaustion and recovery",
        full == total,
        format_args!("in_use={full} usable={total}"),
    );
}

/// The functional tests of tenant memory, in one tenant process.
fn func_main() {
    check_grant();
    // No space is active yet. Only the cursor has a target to flush.
    {
        let space = VmSpace::new();
        let pin = disable_preempt();
        let range = REGION_A..REGION_A + PAGE_SIZE;
        let mut cursor = space.cursor_mut(&pin, &range).unwrap();
        let before = stats();
        TlbFlushOp::for_all().perform_on_current();
        assert_eq!(stats().flush_alls, before.flush_alls);
        cursor.flusher().issue_tlb_flush(TlbFlushOp::for_all());
        cursor.flusher().dispatch_tlb_flush();
        assert_eq!(stats().flush_alls, before.flush_alls + 1);
    }
    let mut t = new_tenant();

    // E2a: map 2 MiB eagerly, then the tenant touches every page.
    let frames = new_frames(PAGES_PER_L1);
    map_frames(&t.space, REGION_A, &frames, rw());
    let s0 = stats();
    t.run(CMD_TOUCH_READ, REGION_A, PAGES_PER_L1, 0, 0);
    let d = stats().since(&s0);
    println!(
        "MEM-RESULT e2-eager pages={} faults={}",
        PAGES_PER_L1,
        faults(&d)
    );
    expect(
        "E2 eager: zero Linux faults after the maps",
        faults(&d) == 0,
        format_args!("({} faults for {} pages)", faults(&d), PAGES_PER_L1),
    );
    // Remove a full L1 range while its neighbor remains populated. Rebuild
    // the first mapping with a different frame and check both translations.
    let neighbor = REGION_A + PAGES_PER_L1 * PAGE_SIZE;
    map_frames(&t.space, neighbor, &frames[..1], rw());
    t.run(CMD_WRITE_ONE, neighbor, 0, 0x1111, 0);
    assert!(klet::has_l1_table(&t.space, REGION_A));
    assert_eq!(unmap_pages(&t.space, REGION_A, PAGES_PER_L1), PAGES_PER_L1);
    assert!(!klet::has_l1_table(&t.space, REGION_A));
    assert!(klet::has_l1_table(&t.space, neighbor));
    map_frames(&t.space, REGION_A, &frames[1..2], rw());
    assert!(klet::has_l1_table(&t.space, REGION_A));
    t.run(CMD_WRITE_ONE, REGION_A, 0, 0x2222, 0);
    assert_eq!(t.run(CMD_READ_ONE, neighbor, 0, 0, 0), 0x1111);
    assert_eq!(t.run(CMD_READ_ONE, REGION_A, 0, 0, 0), 0x2222);
    // Unmap only the first region, so a readable neighbor cannot mask
    // a failure to account for the last PROT_NONE entry.
    assert_eq!(
        protect_pages(&t.space, REGION_A, PAGES_PER_L1, |f, _| *f =
            PageFlags::empty()),
        1
    );
    assert!(klet::has_l1_table(&t.space, REGION_A));
    assert_eq!(unmap_pages(&t.space, REGION_A, PAGES_PER_L1), 1);
    assert!(!klet::has_l1_table(&t.space, REGION_A));
    assert!(klet::has_l1_table(&t.space, neighbor));
    assert_eq!(t.run(CMD_READ_ONE, neighbor, 0, 0, 0), 0x1111);
    assert_eq!(unmap_pages(&t.space, neighbor, 1), 1);

    // Check that an untouched read-only mapping does not set ACCESSED and that
    // the top 2 MiB PMD region can be reclaimed through `unmap`.
    let top_region = (ostd::mm::MAX_USERSPACE_VADDR + PAGE_SIZE) - PAGES_PER_L1 * PAGE_SIZE;
    let ro = PageProperty::new_user(PageFlags::R, CachePolicy::Writeback);
    map_frames(&t.space, top_region, &frames[..1], ro);
    assert_eq!(page_flags(&t.space, top_region), PageFlags::R);
    assert!(klet::has_l1_table(&t.space, top_region));
    assert_eq!(unmap_pages(&t.space, top_region, PAGES_PER_L1 - 1), 1);
    assert!(!klet::has_l1_table(&t.space, top_region));
    drop(frames);

    // E2b: one tenant fault maps sixteen pages; the tenant touches all sixteen.
    t.policy = Policy::FaultAround;
    let h0 = t.handled;
    let s0 = stats();
    t.run(CMD_TOUCH_READ, REGION_F, 16, 0, 0);
    let d = stats().since(&s0);
    println!(
        "MEM-RESULT e2-faultaround pages=16 faults={} kernel_handled={} maps={}",
        faults(&d),
        t.handled - h0,
        d.maps
    );
    expect(
        "E2 fault-around: one Linux fault for sixteen pages",
        faults(&d) == 1,
        format_args!(
            "({} faults, {} handled by the kernel proper)",
            faults(&d),
            t.handled - h0
        ),
    );
    t.policy = Policy::Fatal;
    unmap_pages(&t.space, REGION_F, 16);

    // E3: map, touch, protect read-only, read every page, write one.
    let frames = new_frames(64);
    map_frames(&t.space, REGION_P, &frames, rw());
    t.run(CMD_TOUCH_WRITE, REGION_P, 64, 0x3333, 0);
    let pr = protect_pages(&t.space, REGION_P, 64, |f, _| *f -= PageFlags::W);
    let flags = page_flags(&t.space, REGION_P);
    assert!(flags.contains(PageFlags::ACCESSED | PageFlags::DIRTY));
    assert!(!flags.contains(PageFlags::W));
    let s0 = stats();
    t.run(CMD_TOUCH_READ, REGION_P, 64, 0, 0);
    let d = stats().since(&s0);
    println!(
        "MEM-RESULT e3-reads protected={} pages=64 faults={}",
        pr,
        faults(&d)
    );
    expect(
        "E3: zero faults on the reads after protect",
        faults(&d) == 0,
        format_args!("({} faults)", faults(&d)),
    );
    t.policy = Policy::MakeWritable;
    let h0 = t.handled;
    let s0 = stats();
    t.run(CMD_WRITE_ONE, REGION_P, 0, 0x4444, 0);
    let d = stats().since(&s0);
    println!(
        "MEM-RESULT e3-write mkwrites={} faults={} reported={} kernel_handled={}",
        d.mkwrites,
        d.faults,
        d.reported,
        t.handled - h0
    );
    expect(
        "E3: exactly one write-protection fault on the write",
        d.mkwrites == 1 && d.faults == 0 && d.reported == 1 && t.handled - h0 == 1,
        format_args!(
            "(mkwrites {}, faults {}, reported {})",
            d.mkwrites, d.faults, d.reported
        ),
    );
    t.policy = Policy::Fatal;
    unmap_pages(&t.space, REGION_P, 64);
    drop(frames);

    // E4: map into a fresh 2 MiB region (Linux must allocate a page-table page)
    // inside a disable_preempt() section.
    let f = new_frames(1);
    fill_frames(&f, 0x4040);
    let v = CpuId::current_racy().as_usize();
    let s0 = stats();
    let sw0 = switches(v);
    let sw_in;
    {
        let guard = disable_preempt();
        let mut c = t
            .space
            .cursor_mut(&guard, &(REGION_Q..REGION_Q + PAGE_SIZE))
            .unwrap();
        c.map(f[0].clone(), rw());
        drop(c);
        sw_in = switches(v);
    }
    let d = stats().since(&s0);
    let bad = t.run(CMD_CHECK, REGION_Q, 1, 0x4040, 0);
    println!(
        "MEM-RESULT e4 maps={} switches_in_section={} mismatches={}",
        d.maps,
        sw_in - sw0,
        bad
    );
    expect(
        "E4: map under a preempt guard, mapping correct, no kernelet switch",
        d.maps == 1 && sw_in == sw0 && bad == 0,
        format_args!("(switches {}, mismatches {})", sw_in - sw0, bad),
    );
    unmap_pages(&t.space, REGION_Q, 1);
    drop(f);

    // E10: PROT_NONE keeps the frame and the original access and dirty bits.
    let n = PAGES_PER_L1;
    let frames = new_frames(n);
    map_frames(&t.space, REGION_W, &frames, rw());
    t.run(CMD_TOUCH_WRITE, REGION_W, n, 0x1010, 0);
    let bad0 = t.run(CMD_CHECK, REGION_W, n, 0x1010, 0);
    let s0 = stats();
    let pr = protect_pages(&t.space, REGION_W, n, |f, _| *f = PageFlags::empty());
    let d_none = stats().since(&s0);
    let status = PageFlags::ACCESSED | PageFlags::DIRTY;
    assert_eq!(page_flags(&t.space, REGION_W), status);
    t.policy = Policy::Signal;
    let s1 = stats();
    let got = t.run(CMD_READ_ONE, REGION_W + 5 * PAGE_SIZE, 0, 0, 0);
    let d_read = stats().since(&s1);
    t.policy = Policy::Fatal;

    // The child inherits the protected frame and keeps its accessed and dirty bits.
    let range = REGION_W..REGION_W + PAGE_SIZE;
    let (child, copied) = fork(&t.space, core::slice::from_ref(&range));
    assert_eq!(copied, 1);
    assert_eq!(page_flags(&child, REGION_W), status);
    assert_eq!(
        protect_pages(&child, REGION_W, 1, |f, _| *f = PageFlags::R),
        1
    );
    child.activate(&ostd::irq::disable_local());
    let mut reader = child.reader(REGION_W, size_of::<u64>()).unwrap();
    assert_eq!(reader.read_val::<u64>().unwrap(), 0x1010);
    assert_eq!(page_flags(&child, REGION_W), status | PageFlags::R);
    t.space.activate(&ostd::irq::disable_local());
    drop(child);
    assert_eq!(page_flags(&t.space, REGION_W), status);

    let s2 = stats();
    let pr2 = protect_pages(&t.space, REGION_W, n, |f, _| *f = PageFlags::R);
    let d_back = stats().since(&s2);
    assert_eq!(page_flags(&t.space, REGION_W), status | PageFlags::R);
    let s3 = stats();
    let bad1 = t.run(CMD_CHECK, REGION_W, n, 0x1010, 0);
    let d_check = stats().since(&s3);
    println!(
        "MEM-RESULT e10 pages={} before_mismatches={} to_none={} none_protects={} none_maps={} none_unmaps={} \
         read_faults={} signals={} marker_ok={} back={} back_protects={} back_maps={} back_unmaps={} \
         after_mismatches={} check_faults={}",
        n,
        bad0,
        pr,
        d_none.protects,
        d_none.maps,
        d_none.unmaps,
        faults(&d_read),
        t.signals,
        got as usize == SIGNAL_MARKER,
        pr2,
        d_back.protects,
        d_back.maps,
        d_back.unmaps,
        bad1,
        faults(&d_check)
    );
    expect(
        "E10: PROT_NONE preserves contents and dirty state across fork",
        bad0 == 0
            && pr == n
            && d_none.protects == n as u64
            && d_none.maps == 0
            && d_none.unmaps == 0
            && faults(&d_read) == 1
            && t.signals == 1
            && got as usize == SIGNAL_MARKER
            && pr2 == n
            && d_back.protects == n as u64
            && d_back.maps == 0
            && d_back.unmaps == 0
            && bad1 == 0
            && faults(&d_check) == 0,
        format_args!("(signals {}, mismatches {} then {})", t.signals, bad0, bad1),
    );
    unmap_pages(&t.space, REGION_W, n);
    drop(frames);
    check_lazy_copy(&t.space);
    check_irq_activation(&t.space);
    check_deferred_ticks();
}

/// Several watch samples can arrive while one TICK notification is pending.
fn check_deferred_ticks() {
    static LARGEST_BATCH: AtomicU64 = AtomicU64::new(0);
    ostd::timer::register_counted_callback_on_cpu(|count| {
        if matches!(
            ostd::irq::InterruptLevel::current(),
            ostd::irq::InterruptLevel::L1(ostd::cpu::PrivilegeLevel::Kernel)
        ) {
            LARGEST_BATCH.fetch_max(count, Ordering::Relaxed);
        }
    });
    // A descheduled carrier receives no watch samples. Give a busy host several
    // chances to deliver two samples during the same masked interval.
    let wait_cycles = ostd::time::tsc_khz().max(1_000_000) * 10;
    for _ in 0..5 {
        let irq_guard = ostd::irq::disable_local();
        let started = read_tsc();
        while read_tsc().wrapping_sub(started) < wait_cycles {
            core::hint::spin_loop();
        }
        drop(irq_guard);
        if LARGEST_BATCH.load(Ordering::Relaxed) > 1 {
            break;
        }
    }
    let samples = LARGEST_BATCH.load(Ordering::Relaxed);
    expect(
        "timer retains kernel samples while IRQs are masked",
        samples > 1,
        format_args!("largest batch={samples}"),
    );
}

// ---------------------------------------------------------------------------
// r2: E5
// ---------------------------------------------------------------------------

static A_SPIN_LOCK: SpinLock<u32> = SpinLock::new(0);

/// Exercise a host sleep while a guest task retains its spin lock.
fn r2_main() {
    let space = VmSpace::new();
    let f = new_frames(1);
    let before = stats();
    let held = A_SPIN_LOCK.lock();
    let guard = disable_preempt();
    let cpu = CpuId::current_racy().as_usize();
    let sw0 = switches(cpu);
    let mut cursor = space
        .cursor_mut(&guard, &(REGION_Q..REGION_Q + PAGE_SIZE))
        .unwrap();
    klet::set_map_test_sleep(true);
    cursor.map(f[0].clone(), rw());
    klet::set_map_test_sleep(false);
    drop(cursor);
    let sw1 = switches(cpu);
    drop(guard);
    drop(held);
    let d = stats().since(&before);
    let unmapped = unmap_pages(&space, REGION_Q, 1);
    expect(
        "E5: host sleep while holding a guest spin lock",
        d.maps == 1 && sw0 == sw1 && unmapped == 1,
        format_args!(
            "maps={} switches={} unmapped={}",
            d.maps,
            sw1 - sw0,
            unmapped
        ),
    );
    finish();
}

// ---------------------------------------------------------------------------
// perf: E6 and E9
// ---------------------------------------------------------------------------

/// The costs, in cycles: first touch of a mapped page, one map, a 2 MiB
/// protect and the reads after it, copies from the active space (E6), a fork of
/// 64 MiB, the child's reads, and the munmap (E9).
fn perf_main() {
    let rounds = arg_u64("rounds", 8) as usize;
    let mut t = new_tenant();
    let pool = new_frames(512);

    // E6a: first touch of a mapped page.
    let mut touch = Vec::new();
    let mut touch_faults = 0;
    for _ in 0..rounds {
        map_frames(&t.space, REGION_A, &pool, rw());
        let s0 = stats();
        t.run(CMD_TOUCH_READ, REGION_A, 512, 0, RESULTS);
        touch_faults += faults(&stats().since(&s0));
        touch.extend(t.results(512));
        unmap_pages(&t.space, REGION_A, 512);
    }
    report("first_touch", &mut touch);
    println!(
        "MEM-RESULT e6-first-touch faults={} pages={}",
        touch_faults,
        rounds * 512
    );

    // E6b: map per page.
    let mut single = Vec::new();
    let mut single_avg = Vec::new();
    for _ in 0..rounds {
        let t0 = read_tsc();
        {
            let guard = disable_preempt();
            let mut c = t
                .space
                .cursor_mut(&guard, &(REGION_A..REGION_A + 512 * PAGE_SIZE))
                .unwrap();
            for f in &pool {
                let a = read_tsc();
                c.map(f.clone(), rw());
                single.push(read_tsc() - a);
            }
        }
        single_avg.push((read_tsc() - t0) / 512);
        unmap_pages(&t.space, REGION_A, 512);
    }
    report("map_single", &mut single);
    report("map_single_avg", &mut single_avg);

    // E6c: protect 2 MiB, then 512 reads.
    let mut prot = Vec::new();
    let mut reads = Vec::new();
    let mut read_faults = 0;
    for _ in 0..rounds {
        map_frames(&t.space, REGION_A, &pool, rw());
        t.run(CMD_TOUCH_WRITE, REGION_A, 512, 7, 0);
        let t0 = read_tsc();
        protect_pages(&t.space, REGION_A, 512, |f, _| *f -= PageFlags::W);
        prot.push(read_tsc() - t0);
        let s0 = stats();
        t.run(CMD_TOUCH_READ, REGION_A, 512, 0, RESULTS);
        read_faults += faults(&stats().since(&s0));
        reads.extend(t.results(512));
        unmap_pages(&t.space, REGION_A, 512);
    }
    report("protect_2m", &mut prot);
    report("read_after_protect", &mut reads);
    println!(
        "MEM-RESULT e6-protect faults_on_reads={} pages={}",
        read_faults,
        rounds * 512
    );

    // E6d: a copy from the active space.
    map_frames(&t.space, REGION_A, &pool[..1], rw());
    t.space.activate(&ostd::irq::disable_local());
    let mut c64 = Vec::new();
    let mut c4k = Vec::new();
    let mut buf = vec![0u8; PAGE_SIZE];
    for _ in 0..(rounds * 1000) {
        let a = read_tsc();
        let mut r = t.space.reader(REGION_A + 64, 64).unwrap();
        r.read_fallible(&mut VmWriter::from(&mut buf[..64]))
            .unwrap();
        c64.push(read_tsc() - a);
        let a = read_tsc();
        let mut r = t.space.reader(REGION_A, PAGE_SIZE).unwrap();
        r.read_fallible(&mut VmWriter::from(&mut buf[..])).unwrap();
        c4k.push(read_tsc() - a);
    }
    report("copy_64", &mut c64);
    report("copy_4k", &mut c4k);
    unmap_pages(&t.space, REGION_A, 1);

    // E9: fork of 64 MiB, the child's reads, and munmap.
    let r9 = arg_u64("rounds9", 3) as usize;
    e9(&mut t, &pool[..256], r9);
}

const BIG_PAGES: usize = 16384; // 64 MiB

/// Mirrors Asterinas's `cow_copy_pt`, RAM only.
fn cow_copy_pt(src: &mut CursorMut<'_>, dst: &mut CursorMut<'_>, size: usize) -> usize {
    let start_va = src.virt_addr();
    let end_va = start_va + size;
    let mut remain = size;
    let mut copied = 0;
    let op = |flags: &mut PageFlags, _: &mut CachePolicy| *flags -= PageFlags::W;
    while let Some(mapped_va) = src.find_next(remain) {
        let (va, Some(item)) = src.query().unwrap() else {
            panic!("found a mapped page but the query failed");
        };
        debug_assert_eq!(mapped_va, va.start);
        let VmQueriedItem::MappedRam { frame, mut prop } = item;
        let frame = (*frame).clone();
        src.protect_next(end_va - mapped_va, op).unwrap();
        dst.jump(mapped_va).unwrap();
        op(&mut prop.flags, &mut prop.cache);
        dst.map(frame, prop);
        copied += 1;
        remain = end_va - src.virt_addr();
    }
    copied
}

/// Copy each range through vOSTD and flush the parent once before returning.
fn fork(parent: &VmSpace, mappings: &[Range<Vaddr>]) -> (Arc<VmSpace>, usize) {
    let child = Arc::new(VmSpace::new());
    let mut copied = 0;
    for (k, range) in mappings.iter().enumerate() {
        let guard = disable_preempt();
        let mut src = parent.cursor_mut(&guard, range).unwrap();
        let mut dst = child.cursor_mut(&guard, range).unwrap();
        src.jump(range.start).unwrap();
        dst.jump(range.start).unwrap();
        copied += cow_copy_pt(&mut src, &mut dst, range.len());
        if k == mappings.len() - 1 {
            src.flusher().issue_tlb_flush(TlbFlushOp::for_all());
            src.flusher().dispatch_tlb_flush();
            src.flusher().sync_tlb_flush();
        }
    }
    (child, copied)
}

/// Reaches a drain point of the retire list: `VmSpace::new()`'s `vm_create`
/// stub drains it before it crosses, the caller holding no guard. (The new
/// space is dropped at once and is itself retired.)
fn drain_retired(before: u64) {
    drop(VmSpace::new());
    if stats().drained == before {
        println!("MEM: the retire list was not drained");
        FAILED.store(true, Ordering::Relaxed);
    }
}

fn e9(t: &mut Tenant, pool: &[UFrame], rounds: usize) {
    let big = REGION_BIG..REGION_BIG + BIG_PAGES * PAGE_SIZE;
    let mappings = [
        TEXT..TEXT + PAGE_SIZE * 2,
        RESULTS..RESULTS + RESULT_PAGES * PAGE_SIZE,
        big.clone(),
    ];
    let (mut f_t, mut fr_t, mut cr_t, mut pr_t, mut un_t) =
        (vec![], vec![], vec![], vec![], vec![]);
    for _ in 0..rounds {
        // The parent: 64 MiB over the pool, every page touched before the
        // fork begins.
        {
            let guard = disable_preempt();
            let mut c = t.space.cursor_mut(&guard, &big).unwrap();
            for i in 0..BIG_PAGES {
                c.map(pool[i % pool.len()].clone(), rw());
            }
        }
        t.run(CMD_TOUCH_READ, REGION_BIG, BIG_PAGES, 0, 0);

        let s0 = stats();
        let t0 = read_tsc();
        let (child, copied) = fork(&t.space, &mappings);
        let t1 = read_tsc();
        let d_fork = stats().since(&s0);

        let mut ct = Tenant::new(child.clone());
        let s1 = stats();
        let t2 = read_tsc();
        ct.run(CMD_TOUCH_READ, REGION_BIG, BIG_PAGES, 0, 0);
        let t3 = read_tsc();
        let d_child = stats().since(&s1);

        let s2 = stats();
        let t4 = read_tsc();
        t.run(CMD_TOUCH_READ, REGION_BIG, BIG_PAGES, 0, 0);
        let t5 = read_tsc();
        let d_parent = stats().since(&s2);

        let t6 = read_tsc();
        let n = unmap_pages(&t.space, REGION_BIG, BIG_PAGES);
        let t7 = read_tsc();

        println!(
            "MEM-RESULT e9 copied={} fork_maps={} fork_protects={} fork_flush_alls={} \
             child_read_faults={} parent_reread_faults={} munmapped={}",
            copied,
            d_fork.maps,
            d_fork.protects,
            d_fork.flush_alls,
            faults(&d_child),
            faults(&d_parent),
            n
        );
        expect(
            "E9: one for_all flush in the fork",
            d_fork.flush_alls == 1,
            format_args!("({} flush-alls)", d_fork.flush_alls),
        );
        f_t.push(t1 - t0);
        fr_t.push(t1 - t0 + t3 - t2);
        cr_t.push(t3 - t2);
        pr_t.push(t5 - t4);
        un_t.push(t7 - t6);

        let before = stats().drained;
        drop(ct);
        drop(child);
        t.space.activate(&ostd::irq::disable_local());
        drain_retired(before);
    }
    report("fork_64m", &mut f_t);
    report("fork_child_reads_64m", &mut fr_t);
    report("child_reads_64m", &mut cr_t);
    report("parent_rereads_64m", &mut pr_t);
    report("munmap_64m", &mut un_t);
}

// ---------------------------------------------------------------------------
// Balloon growth, host reclaim and regrowth
// ---------------------------------------------------------------------------

// The driver sends a byte after it observes the drop in backed pages.
fn wait_for_reclaim(phase: &str) {
    println!("BALLOON-READY-{}", phase);
    let mut ack = [0];
    assert_eq!(ostd::console::read_bytes(&mut ack), 1);
    assert_eq!(ack[0], b'+');
    println!("BALLOON-ACK-{}", phase);
}

// In the 4-to-8 MiB fixture only the startup range can supply this run.
fn check_aligned_run() {
    const RUN_BYTES: usize = 2 * 1024 * 1024;
    const RUN_PAGES: usize = RUN_BYTES / PAGE_SIZE;

    let _occupied = new_frames(RUN_PAGES);
    wait_for_reclaim("INITIAL");
    let segment = FrameAllocOptions::new()
        .alloc_segment(RUN_PAGES)
        .expect("a small reclaimed block must not hide the aligned 2 MiB run");
    assert!(segment.paddr().is_multiple_of(RUN_BYTES));
}

// Keep a tenant mapping alive while the Linux test driver invokes the
// system shrinkers. Exhausting the grant again requires remapping the holes.
fn balloon_main() {
    let mut tenant = new_tenant();
    let total = allocator::total_frames();
    const SLOT_BYTES: usize = 64;
    let max_mib = arg_u64("max_mib", 0) as usize;
    let pages = max_mib * (1 << 20) / PAGE_SIZE;
    assert_eq!(total, pages - (pages * SLOT_BYTES).div_ceil(PAGE_SIZE));
    let live = new_frames(64);
    map_frames(&tenant.space, REGION_A, &live, rw());
    tenant.run(CMD_TOUCH_WRITE, REGION_A, live.len(), 0x77, 0);
    if max_mib == 8 {
        check_aligned_run();
    } else {
        wait_for_reclaim("INITIAL");
    }
    let mut held = Vec::with_capacity(total);
    for round in 0..2 {
        while let Ok(frame) = FrameAllocOptions::new().alloc_frame() {
            held.push(frame);
        }
        assert_eq!(allocator::frames_in_use(), total);
        held.clear();
        if round == 0 {
            wait_for_reclaim("FULL");
        }
    }
    let bad = tenant.run(CMD_CHECK, REGION_A, live.len(), 0x77, 0);
    assert_eq!(unmap_pages(&tenant.space, REGION_A, live.len()), live.len());
    expect(
        "balloon regrowth preserves live mappings",
        bad == 0,
        format_args!("mismatches={bad}"),
    );
}

/// Keeps 512 mappings live while a Linux process drives the host into swap.
fn pressure_main() {
    let mut t = new_tenant();
    let n = 512;
    let frames = new_frames(n);
    map_frames(&t.space, REGION_A, &frames, rw());
    t.run(CMD_TOUCH_WRITE, REGION_A, n, 0x7070, 0);
    let bad0 = t.run(CMD_CHECK, REGION_A, n, 0x7070, 0);
    let wait_ms = arg_u64("wait_ms", 30000);
    println!(
        "E7-MAPPED pages={} mismatches={} waiting {} ms in user mode",
        n, bad0, wait_ms
    );
    let s0 = stats();
    t.run(CMD_SPIN, 0, 0, wait_ms * ostd::time::tsc_khz(), 0);
    let d_wait = stats().since(&s0);
    println!("E7-READBACK faults_during_wait={}", faults(&d_wait));

    // Every entry, through the page-table walk: present, and the frame it was.
    let mut present = 0;
    let mut same = 0;
    {
        let guard = disable_preempt();
        let mut c = t
            .space
            .cursor(&guard, &(REGION_A..REGION_A + n * PAGE_SIZE))
            .unwrap();
        for (i, f) in frames.iter().enumerate() {
            c.jump(REGION_A + i * PAGE_SIZE).unwrap();
            if let (_, Some(VmQueriedItem::MappedRam { frame, prop })) = c.query().unwrap() {
                present += 1;
                if frame.paddr() == f.paddr() && prop.flags.contains(PageFlags::RW) {
                    same += 1;
                }
            }
        }
    }
    let s1 = stats();
    let bad1 = t.run(CMD_CHECK, REGION_A, n, 0x7070, 0);
    let d_read = stats().since(&s1);
    println!(
        "MEM-RESULT e7 pages={} present={} same_frame={} read_faults={} mismatches={}",
        n,
        present,
        same,
        faults(&d_read),
        bad1
    );
    expect(
        "E7: every entry still present after reclaim, contents intact, no fault on the reads",
        present == n && same == n && faults(&d_read) == 0 && bad1 == 0 && bad0 == 0,
        format_args!(
            "(present {}, read faults {}, mismatches {})",
            present,
            faults(&d_read),
            bad1
        ),
    );
    unmap_pages(&t.space, REGION_A, n);
}

// ---------------------------------------------------------------------------
// conc: E8 and E11, two virtual CPUs
// ---------------------------------------------------------------------------

static PHASE: AtomicUsize = AtomicUsize::new(0);
static DONE_B: AtomicUsize = AtomicUsize::new(0);
static HOLD_T: AtomicU64 = AtomicU64::new(0);
static RELEASE_T: AtomicU64 = AtomicU64::new(0);
static STOP: AtomicBool = AtomicBool::new(false);
static SPACE_S: SpinLock<Option<Arc<VmSpace>>> = SpinLock::new(None);
static SPACE_D: SpinLock<Option<Arc<VmSpace>>> = SpinLock::new(None);
static REMOTE_READY: AtomicBool = AtomicBool::new(false);
static REQUESTED_PAGES: AtomicUsize = AtomicUsize::new(0);
static RETURNED_PAGES: AtomicUsize = AtomicUsize::new(0);
static RETURNED_START: AtomicUsize = AtomicUsize::new(0);

const SHORT_PAGES: usize = 3;
const REMOTE_PAGES: usize = 8;
const E8_PAGES: usize = 64;

fn mark_frames(frames: &[UFrame]) {
    for (i, frame) in frames.iter().enumerate() {
        frame.write_bytes(0, &[i as u8 + 1; PAGE_SIZE]).unwrap();
    }
}

fn spin_ms(ms: u64) {
    let end = read_tsc() + ms * ostd::time::tsc_khz();
    while read_tsc() < end {
        core::hint::spin_loop();
    }
}

fn wait_phase(p: usize) {
    while PHASE.load(Ordering::Acquire) < p {
        core::hint::spin_loop();
    }
}

fn conc_spawn() {
    if num_cpus() < 2 {
        println!("MEM: conc needs two virtual CPUs");
        poweroff(ExitCode::Failure);
    }
    *SPACE_S.lock() = Some(Arc::new(VmSpace::new()));
    *SPACE_D.lock() = Some(Arc::new(VmSpace::new()));
    spawn(1, conc_b);
    AP_TASK_QUEUED.store(true, Ordering::Release);
    spawn(0, conc_a);
}

fn s_space() -> Arc<VmSpace> {
    SPACE_S.lock().clone().unwrap()
}

// The three distinct sizes identify successive requests. The peer cannot
// overwrite the address until we have read it and sent the next request.
fn request_remote_free(pages: usize) -> usize {
    REQUESTED_PAGES.store(pages, Ordering::Release);
    while RETURNED_PAGES.load(Ordering::Acquire) != pages {
        core::hint::spin_loop();
    }
    RETURNED_START.load(Ordering::Relaxed)
}

fn free_when_requested<T: HasPaddr + HasSize>(block: T, free_fn: impl FnOnce(T)) {
    let pages = block.size() / PAGE_SIZE;
    let start = block.paddr();
    while REQUESTED_PAGES.load(Ordering::Acquire) != pages {
        core::hint::spin_loop();
    }
    free_fn(block);
    RETURNED_START.store(start, Ordering::Relaxed);
    RETURNED_PAGES.store(pages, Ordering::Release);
}

fn check_remote_free() {
    let total = allocator::total_frames();
    let mut held = Vec::with_capacity(total);
    let options = FrameAllocOptions::new();
    // All three allocations on vCPU 1 must be live before we exhaust the grant.
    while !REMOTE_READY.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    while let Ok(frame) = options.alloc_frame() {
        held.push(frame);
    }
    assert_eq!(allocator::frames_in_use(), total);
    assert_eq!(allocator::peak_frames_in_use(), total);

    let last = request_remote_free(1);
    assert_eq!(allocator::frames_in_use(), total - 1);
    let frame = options.alloc_frame().unwrap();
    assert_eq!(allocator::frames_in_use(), total);

    // A three-page segment must be reusable without a fourth free page.
    let short_start = request_remote_free(SHORT_PAGES);
    assert_eq!(allocator::frames_in_use(), total - SHORT_PAGES);
    assert_eq!(allocator::peak_frames_in_use(), total);
    let short = options.alloc_segment(SHORT_PAGES).unwrap();
    assert_eq!(allocator::frames_in_use(), total);

    let start = request_remote_free(REMOTE_PAGES);
    assert_eq!(allocator::frames_in_use(), total - REMOTE_PAGES);
    assert_eq!(allocator::peak_frames_in_use(), total);
    let segment = options.alloc_segment(REMOTE_PAGES).unwrap();
    assert_eq!(allocator::frames_in_use(), total);
    let allocated = segment.paddr();
    drop(segment);

    // A refill must not hide the last few pages or count them as in use.
    for free in (1..=REMOTE_PAGES).rev() {
        assert_eq!(allocator::frames_in_use(), total - free);
        held.push(options.alloc_frame().unwrap());
    }
    assert_eq!(allocator::frames_in_use(), total);
    drop(held);
    expect(
        "last grant page returned by another vCPU",
        frame.paddr() == last,
        format_args!("returned={last:#x} allocated={:#x}", frame.paddr()),
    );
    expect(
        "three-page grant segment returned by another vCPU",
        short.paddr() == short_start,
        format_args!("returned={short_start:#x} allocated={:#x}", short.paddr()),
    );
    expect(
        "contiguous grant pages returned by another vCPU",
        allocated == start,
        format_args!("returned={start:#x} allocated={allocated:#x}"),
    );
}

fn release_remote_frames() {
    let options = FrameAllocOptions::new();
    let last = options.alloc_frame().unwrap();
    let short = options.alloc_segment(SHORT_PAGES).unwrap();
    let segment = options.alloc_segment(REMOTE_PAGES).unwrap();
    REMOTE_READY.store(true, Ordering::Release);
    free_when_requested(last, drop);
    free_when_requested(short, drop);
    // Force the peer to coalesce pages from the single-page cache.
    free_when_requested(segment, |run| run.into_iter().for_each(drop));
}

/// Virtual CPU 0: maps and unmaps in a loop (E8.1), holds a cursor while
/// sleeping in `vm_alloc_page_tables` (E8.2), then exits a process under a copy (E11).
fn conc_a() {
    check_remote_free();
    let dur = arg_u64("dur", 3000);
    let space = s_space();
    space.activate(&ostd::irq::disable_local());
    let pool = new_frames(E8_PAGES);

    // E8.1: a copy can span two mappings of the same address. Keep each
    // page's contents stable while mapped and poison it only after unmap.
    PHASE.store(1, Ordering::Release);
    let s0 = stats();
    let end = read_tsc() + dur * ostd::time::tsc_khz();
    let mut iters = 0u64;
    while read_tsc() < end {
        mark_frames(&pool);
        map_frames(&space, REGION_A, &pool, rw());
        let n = unmap_pages(&space, REGION_A, E8_PAGES);
        assert_eq!(n, E8_PAGES);
        for f in &pool {
            f.write_bytes(0, &[0xff; PAGE_SIZE]).unwrap();
        }
        iters += 1;
    }
    STOP.store(true, Ordering::Release);
    while DONE_B.load(Ordering::Acquire) < 1 {
        core::hint::spin_loop();
    }
    let d = stats().since(&s0);
    println!(
        "MEM-RESULT e8-loop iterations={} maps={} unmaps={} owner_checks={}",
        iters, d.maps, d.unmaps, d.owner_checks
    );

    // E8.2: hold a mutable cursor while sleeping in `vm_alloc_page_tables`.
    PHASE.store(2, Ordering::Release);
    {
        let guard = disable_preempt();
        let mut c = space
            .cursor_mut(&guard, &(REGION_Q..REGION_Q + 4 * PAGE_SIZE))
            .unwrap();
        klet::set_map_test_sleep(true);
        HOLD_T.store(read_tsc(), Ordering::Release);
        for f in &pool[..4] {
            c.map(f.clone(), rw());
        }
        klet::set_map_test_sleep(false);
        RELEASE_T.store(read_tsc(), Ordering::Release);
    }
    while DONE_B.load(Ordering::Acquire) < 2 {
        core::hint::spin_loop();
    }
    unmap_pages(&space, REGION_Q, 16);

    // E11: a process exits under a copy into its memory.
    let x = Arc::new(VmSpace::new());
    *SPACE_S.lock() = Some(x.clone());
    x.activate(&ostd::irq::disable_local());
    let victims = new_frames(E8_PAGES);
    let victim_paddrs: Vec<usize> = victims.iter().map(|f| f.paddr()).collect();
    map_frames(&x, REGION_A, &victims, rw());
    drop(victims); // the entries hold the only references now
    PHASE.store(3, Ordering::Release);
    while DONE_B.load(Ordering::Acquire) < 3 {
        core::hint::spin_loop(); // B has started copying
    }
    spin_ms(20);
    let n = unmap_pages(&x, REGION_A, E8_PAGES); // the exit's unmap
    // Reallocate at once: freed frames come straight back.
    let fresh = new_frames(E8_PAGES);
    let reused = fresh
        .iter()
        .filter(|f| victim_paddrs.contains(&f.paddr()))
        .count();
    mark_frames(&fresh);
    spin_ms(30);
    STOP.store(true, Ordering::Release);
    while DONE_B.load(Ordering::Acquire) < 4 {
        core::hint::spin_loop();
    }
    let mut corrupted = 0;
    let mut page = vec![0u8; PAGE_SIZE];
    for (i, f) in fresh.iter().enumerate() {
        f.read_bytes(0, &mut page).unwrap();
        if page.iter().any(|&byte| byte != i as u8 + 1) {
            corrupted += 1;
        }
    }
    // Drop the last reference with interrupts off, as the post-schedule
    // handler would: Drop must neither sleep nor cross.
    let d_space = SPACE_D.lock().clone().unwrap();
    d_space.activate(&ostd::irq::disable_local()); // vCPU 0 lets go of x
    *SPACE_S.lock() = None;
    let before = stats().drained;
    let retired0 = stats().retired;
    {
        let irq = ostd::irq::disable_local();
        drop(x);
        drop(irq);
    }
    let deferred = stats().retired - retired0;
    let frames_before_drain = stats().frames_in_use;
    drain_retired(before);
    let reaped = stats().drained - before;
    println!(
        "MEM-RESULT e11 unmapped={} reused_frames={} corrupted={} retired_in_irq_off={} drained={} frames_before_drain={} frames_after={}",
        n,
        reused,
        corrupted,
        deferred,
        reaped,
        frames_before_drain,
        stats().frames_in_use
    );
    drop(fresh);

    // Verdicts, all on vCPU 0.
    let E8Result {
        whole,
        partial,
        absent,
        bad,
        waited_us: waited,
        wait_sleeps: sleeps,
        cas_retries: cas,
        switches_v0: sw0,
        switches_v1: sw1,
        acquired_after_release: after_release,
    } = *E8_RESULT.lock();
    println!(
        "MEM-RESULT e8-reads whole={} partial={} absent={} mismatches={}",
        whole, partial, absent, bad
    );
    println!(
        "MEM-RESULT e8-contended waited_us={} wait_sleeps={} cas_retries={} switches_v0={} switches_v1={} acquired_after_release={}",
        waited, sleeps, cas, sw0, sw1, after_release
    );
    expect(
        "E8: mapped bytes copied, uncopied bytes untouched",
        bad == 0 && whole > 0 && absent + partial > 0,
        format_args!("(whole {whole}, partial {partial}, absent {absent}, mismatches {bad})"),
    );
    expect(
        "E8: the second cursor slept in vm_wait and got the lock after the release, \
            no spinning, no kernelet task switch",
        sleeps >= 1 && after_release == 1 && cas <= 4 && sw0 == 0 && sw1 == 0,
        format_args!(
            "(slept {} time(s), waited {} us, {} CAS retries)",
            sleeps, waited, cas
        ),
    );
    expect(
        "E11: reused frames stayed intact, the space retired with interrupts off and drained later",
        reused > 0 && corrupted == 0 && n == E8_PAGES && deferred == 1 && reaped >= 1,
        format_args!(
            "(corrupted {}, deferred {}, reaped {})",
            corrupted, deferred, reaped
        ),
    );
    finish();
}

#[derive(Clone, Copy, Default)]
struct E8Result {
    whole: u64,
    partial: u64,
    absent: u64,
    bad: u64,
    waited_us: u64,
    wait_sleeps: u64,
    cas_retries: u64,
    switches_v0: u64,
    switches_v1: u64,
    acquired_after_release: u64,
}

static E8_RESULT: SpinLock<E8Result> = SpinLock::new(E8Result {
    whole: 0,
    partial: 0,
    absent: 0,
    bad: 0,
    waited_us: 0,
    wait_sleeps: 0,
    cas_retries: 0,
    switches_v0: 0,
    switches_v1: 0,
    acquired_after_release: 0,
});

// ---------------------------------------------------------------------------
// kill: E11's second half. One carrier of a two-thread process is preempted,
// signalled, stopped and continued, and then killed from outside, while the
// other thread keeps faulting in the same address space; the kill ends the
// whole sandbox. The killed carrier's tenant runs the rewind check meanwhile.
// ---------------------------------------------------------------------------

static X_SPACE: SpinLock<Option<Arc<VmSpace>>> = SpinLock::new(None);

/// vCPU 1: creates the space, so that the carrier that dies is the one that
/// made the address space (the memory controller's owner must not be it: the
/// endovisor makes the holder's main thread the owner of every space), then runs the
/// rewind check in user mode until it is killed, while the runtime preempts,
/// signals, stops and continues its carrier.
fn kill_victim() {
    let mut t = new_tenant();
    *X_SPACE.lock() = Some(t.space.clone());
    PHASE.store(1, Ordering::Release);
    println!("MEM-KILL-ME vcpu=1");
    t.run(
        CMD_COUNT,
        RESULTS,
        200_000,
        60_000 * ostd::time::tsc_khz(),
        0,
    );
    println!("MEM-KILL vcpu 1 was not killed");
    FAILED.store(true, Ordering::Relaxed);
}

/// vCPU 0: a second thread of the same process, demand-faulting in a loop
/// until its sibling's carrier dies, and the sandbox with it. It reports its
/// progress twice a second; it reports nothing else, because the sandbox ends
/// under it.
fn kill_survivor() {
    wait_phase(1);
    let x = X_SPACE.lock().clone().unwrap();
    let mut t = Tenant::new(x);
    t.policy = Policy::FaultAround;
    let dur = arg_u64("dur", 6000);
    let end = read_tsc() + dur * ostd::time::tsc_khz();
    let s0 = stats();
    let mut rounds = 0;
    let mut next_report = read_tsc();
    while read_tsc() < end {
        t.run(CMD_TOUCH_READ, REGION_F, 64, 0, 0);
        unmap_pages(&t.space, REGION_F, 64);
        rounds += 1;
        if read_tsc() >= next_report {
            next_report = read_tsc() + 500 * ostd::time::tsc_khz();
            println!(
                "MEM-KILL survivor rounds={} faults={}",
                rounds,
                faults(&stats().since(&s0))
            );
        }
    }
    // Reached only if the kill never came, or did not end the sandbox.
    let d = stats().since(&s0);
    expect(
        "E11 kill: the kill of vCPU 1's carrier ended the sandbox before this thread finished",
        false,
        format_args!("({} rounds, {} faults)", rounds, faults(&d)),
    );
    finish();
}

// ---------------------------------------------------------------------------
// killidle, killspin: a kill must end the sandbox wherever the carrier is
// ---------------------------------------------------------------------------

static SPINNING: AtomicBool = AtomicBool::new(false);

/// vCPU 1, in `killspin`: a kernel task that never leaves kernelet code and
/// calls no service, so that only the watch timer can notice a kill.
fn kill_spinner() {
    SPINNING.store(true, Ordering::Release);
    loop {
        core::hint::spin_loop();
    }
}

/// vCPU 0: once vCPU 1 is where the scenario wants it (idle, or spinning),
/// says so for the runtime, which then kills vCPU 1's carrier, and runs its
/// tenant in user mode for `dur` ms in steps of 50 ms. The kill must end the
/// sandbox long before that; reaching the end is the failure.
fn kill_outlive(what: &str) {
    // In the spin case the kill must interrupt the target inside the task loop.
    let ready = if what == "spin" { &SPINNING } else { &AP_UP };
    while !ready.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let mut t = new_tenant();
    let dur = arg_u64("dur", 10_000);
    let end = read_tsc() + dur * ostd::time::tsc_khz();
    println!(
        "MEM-KILL-READY vcpu 1 is {}",
        if what == "spin" {
            "spinning in a kernel task"
        } else {
            "idle"
        }
    );
    while read_tsc() < end {
        t.run(CMD_SPIN, 0, 0, 50 * ostd::time::tsc_khz(), 0);
    }
    expect(
        "kill: the kill of vCPU 1's carrier ended the sandbox before vCPU 0's tenant finished",
        false,
        format_args!("(vCPU 1 {})", what),
    );
    finish();
}

/// Virtual CPU 1: copies out of the space while vCPU 0 maps and unmaps it
/// (E8.1), opens a contended cursor (E8.2), then copies into a space whose
/// process exits (E11).
fn conc_b() {
    expect(
        "AP bootstrap precedes first task",
        AP_UP.load(Ordering::Acquire),
        format_args!("vCPU 1"),
    );
    let space = s_space();
    space.activate(&ostd::irq::disable_local());
    release_remote_frames();

    wait_phase(1);
    let mut buf = vec![0u8; PAGE_SIZE];
    let (mut whole, mut partial, mut absent, mut bad) = (0, 0, 0, 0);
    while !STOP.load(Ordering::Acquire) {
        for i in 0..E8_PAGES {
            let va = REGION_A + i * PAGE_SIZE;
            let mut r = space.reader(va, PAGE_SIZE).unwrap();
            buf.fill(0);
            let mut writer = VmWriter::from(&mut buf[..]);
            let copied = match r.read_fallible(&mut writer) {
                Ok(PAGE_SIZE) => {
                    whole += 1;
                    PAGE_SIZE
                }
                Err((ostd::Error::PageFault, 0)) => {
                    absent += 1;
                    0
                }
                Err((ostd::Error::PageFault, n)) if n < PAGE_SIZE => {
                    partial += 1;
                    n
                }
                result => panic!("unexpected copy result {result:?}"),
            };
            let left = PAGE_SIZE - copied;
            if r.remain() != left
                || writer.avail() != left
                || buf[..copied].iter().any(|&byte| byte != i as u8 + 1)
                || buf[copied..].iter().any(|&byte| byte != 0)
            {
                bad += 1;
            }
        }
    }
    STOP.store(false, Ordering::Release);
    DONE_B.store(1, Ordering::Release);

    // E8.2
    wait_phase(2);
    while HOLD_T.load(Ordering::Acquire) == 0 {
        core::hint::spin_loop();
    }
    spin_ms(5); // The holder is still asleep in its first call to `vm_alloc_page_tables`.
    let s0 = stats();
    let sw0 = switches(0);
    let sw1 = switches(1);
    let f = new_frames(1);
    let t0 = read_tsc();
    {
        let guard = disable_preempt();
        let mut c = space
            .cursor_mut(
                &guard,
                &(REGION_Q + 8 * PAGE_SIZE..REGION_Q + 9 * PAGE_SIZE),
            )
            .unwrap();
        let t1 = read_tsc();
        let after = (t1 >= RELEASE_T.load(Ordering::Acquire)
            && RELEASE_T.load(Ordering::Acquire) != 0) as u64;
        c.map(f[0].clone(), rw());
        let d = stats().since(&s0);
        *E8_RESULT.lock() = E8Result {
            whole,
            partial,
            absent,
            bad,
            waited_us: (t1 - t0) * 1000 / ostd::time::tsc_khz(),
            wait_sleeps: d.wait_sleeps,
            cas_retries: d.lock_cas_retries,
            switches_v0: switches(0) - sw0,
            switches_v1: switches(1) - sw1,
            acquired_after_release: after,
        };
    }
    DONE_B.store(2, Ordering::Release);

    // E11
    wait_phase(3);
    let x = s_space();
    x.activate(&ostd::irq::disable_local());
    let pattern = vec![0xb0u8; PAGE_SIZE];
    let mut first = x.writer(REGION_A, PAGE_SIZE).unwrap();
    assert_eq!(
        first.write_fallible(&mut VmReader::from(&pattern[..])),
        Ok(PAGE_SIZE)
    );
    DONE_B.store(3, Ordering::Release);
    while !STOP.load(Ordering::Acquire) {
        for i in 0..E8_PAGES {
            let mut w = x.writer(REGION_A + i * PAGE_SIZE, PAGE_SIZE).unwrap();
            let _ = w.write_fallible(&mut VmReader::from(&pattern[..]));
        }
    }
    drop(x);
    let d_space = SPACE_D.lock().clone().unwrap();
    d_space.activate(&ostd::irq::disable_local()); // vCPU 1 lets go of x
    DONE_B.store(4, Ordering::Release);
}
