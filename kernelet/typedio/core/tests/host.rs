// SPDX-License-Identifier: MPL-2.0
//! Host state-machine tests with process-local shims; no Linux module is loaded.
#![cfg(feature = "host")]
use std::{
    ffi::c_void,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use typed_io::{abi::*, host::*, *};

struct MockLock(AtomicBool);
#[unsafe(no_mangle)]
extern "C" fn tio_c_lock_new(_: bool) -> *mut c_void {
    Box::into_raw(Box::new(MockLock(AtomicBool::new(false)))).cast()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_lock_free(p: *mut c_void) {
    // SAFETY: Matches the unique allocation above, after all guards have ended.
    drop(unsafe { Box::from_raw(p.cast::<MockLock>()) });
}
#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_lock(p: *mut c_void, _: bool) -> usize {
    // SAFETY: Framework retains the lock during acquisition and release.
    let lock = unsafe { &*p.cast::<MockLock>() };
    while lock.0.swap(true, Ordering::Acquire) {
        std::thread::yield_now();
    }
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_unlock(p: *mut c_void, _: bool, _: usize) {
    // SAFETY: Matches the guard's acquisition on this live lock.
    unsafe { &*p.cast::<MockLock>() }
        .0
        .store(false, Ordering::Release);
}
struct Page {
    bytes: Mutex<[u8; 4096]>,
}
struct MockHost {
    pages: Vec<Arc<Page>>,
    mapped: AtomicBool,
    fail_copy: AtomicBool,
    notifications: AtomicUsize,
}
impl MockHost {
    fn new() -> Self {
        Self {
            pages: (0..2)
                .map(|_| {
                    Arc::new(Page {
                        bytes: Mutex::new([0; 4096]),
                    })
                })
                .collect(),
            mapped: AtomicBool::new(true),
            fail_copy: AtomicBool::new(false),
            notifications: AtomicUsize::new(0),
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_grant_pin(
    handle: usize,
    paddr: u64,
    len: u64,
    max: u32,
    out: *mut usize,
) -> i32 {
    // SAFETY: Test keeps MockHost alive until Instance::detach returns.
    let h = unsafe { &*(handle as *const MockHost) };
    let Some(end) = paddr.checked_add(len) else {
        return -EINVAL;
    };
    if !h.mapped.load(Ordering::Acquire) || paddr < 4096 || end > 12288 || len == 0 {
        return -EINVAL;
    }
    let first = (paddr as usize - 4096) / 4096;
    let nr = (paddr as usize % 4096 + len as usize).div_ceil(4096);
    if nr > max as usize {
        return -EINVAL;
    }
    for i in 0..nr {
        // SAFETY: Framework reserved max entries; each output owns one page reference.
        unsafe {
            out.add(i)
                .write(Arc::into_raw(h.pages[first + i].clone()) as usize)
        };
    }
    nr as i32
}
#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_unpin(pages: *const usize, nr: usize) {
    for i in 0..nr {
        // SAFETY: Each entry carries exactly one previously pinned strong reference.
        drop(unsafe { Arc::from_raw(pages.add(i).read() as *const Page) });
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_page_copy(
    page: usize,
    offset: usize,
    bytes: *mut u8,
    len: usize,
    write: bool,
) {
    // SAFETY: Lease retains page and framework checked both ranges.
    let mut p = unsafe { &*(page as *const Page) }.bytes.lock().unwrap();
    // SAFETY: The caller's byte range is live and the page range is checked.
    unsafe {
        if write {
            std::ptr::copy_nonoverlapping(bytes, p.as_mut_ptr().add(offset), len);
        } else {
            std::ptr::copy_nonoverlapping(p.as_ptr().add(offset), bytes, len);
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_copy_from(_: usize, dst: *mut u8, src: u64, len: usize) -> i32 {
    if src == 0 {
        return -EFAULT;
    }
    // SAFETY: Tests supply live private snapshots of the exact requested lengths.
    unsafe { std::ptr::copy_nonoverlapping(src as *const u8, dst, len) };
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_copy_to(handle: usize, dst: u64, src: *const u8, len: usize) -> i32 {
    // SAFETY: Test keeps the host alive until detach.
    if dst == 0
        || unsafe { &*(handle as *const MockHost) }
            .fail_copy
            .load(Ordering::Relaxed)
    {
        return -EFAULT;
    }
    // SAFETY: Tests supply suitably sized live output buffers.
    unsafe { std::ptr::copy_nonoverlapping(src, dst as *mut u8, len) };
    0
}
#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_notify(handle: usize, _: u32, _: u32) {
    // SAFETY: Instance route lock excludes detach, which ends this borrow's lifetime.
    unsafe { &*(handle as *const MockHost) }
        .notifications
        .fetch_add(1, Ordering::Relaxed);
}

#[derive(Message)]
struct Request {
    buffers: BoundedVec<KletBuf<Writable>, 2>,
    valid: bool,
}
struct TestProtocol;
impl Protocol for TestProtocol {
    type Config = u32;
    type Request = Request;
    type Reply = u64;
    const ID: u64 = 42;
}
static TEST_LOCK: Mutex<()> = Mutex::new(());
static REQUESTS: Mutex<Vec<AcceptedRequest<TestProtocol>>> = Mutex::new(Vec::new());
static DETACHED: AtomicUsize = AtomicUsize::new(0);
struct TestBackend;
impl Backend<TestProtocol> for TestBackend {
    fn handle(&self, request: AcceptedRequest<TestProtocol>) {
        REQUESTS.lock().unwrap().push(request);
    }
    fn detached(&self, _: Caller) {
        DETACHED.fetch_add(1, Ordering::Relaxed);
    }
}
fn factory(id: u32, _: u32, _: u64) -> Result<Attachment, i32> {
    Attachment::new::<TestProtocol, _>(id, TestBackend, 7, 2)
}
fn call(i: &Arc<Instance>, op: u64, a: [u64; 4]) -> i64 {
    i.service(0, op, a)
}
fn request_wire(slots: &[u32]) -> <Request as Message>::Wire {
    let mut wire = zero_wire::<Request>();
    wire.v0_f1 = [1];
    wire.v0_f0.len = (slots.len() as u32).to_le_bytes();
    for (desc, slot) in wire.v0_f0.values.iter_mut().zip(slots) {
        desc[..8].copy_from_slice(&4096u64.to_le_bytes());
        desc[8..16].copy_from_slice(&512u64.to_le_bytes());
        desc[16..20].copy_from_slice(&slot.to_le_bytes());
        desc[20..].copy_from_slice(&ACCESS_WRITE.to_le_bytes());
    }
    wire
}
fn submit(i: &Arc<Instance>, q: u64, wire: &<Request as Message>::Wire, tag: u64) -> i64 {
    call(
        i,
        SUBMIT,
        [
            q,
            wire as *const _ as u64,
            size_of::<<Request as Message>::Wire>() as u64,
            tag,
        ],
    )
}
fn pop(i: &Arc<Instance>, q: u64) -> (i64, PopOut) {
    let mut out = PopOut::default();
    let r = call(i, POP, [q, &mut out as *mut _ as u64, 0, 0]);
    (r, out)
}
#[test]
fn rollback_credits_returns_irqs_close_and_detach() {
    let _test = TEST_LOCK.lock().unwrap();
    DETACHED.store(0, Ordering::Relaxed);
    let h = Box::new(MockHost::new());
    // SAFETY: h stays live until detach below; no Linux state is used by mock shims.
    let instance = unsafe { Instance::new(&*h as *const _ as usize) }.unwrap();
    let mut registry = Registry::new().unwrap();
    registry.register(3, factory).unwrap();
    assert_eq!(registry.attach(&instance, 3, 0, 0).unwrap(), 0);
    let mut info = DeviceInfo::default();
    assert_eq!(
        call(&instance, DISCOVER, [42, 0, &mut info as *mut _ as u64, 0]),
        0
    );
    assert_eq!(
        call(&instance, DISCOVER, [42, 1, &mut info as *mut _ as u64, 0]),
        -(ENOENT as i64)
    );
    let options = QueueOptions {
        depth: 1,
        buffer_slots: 2,
        max_buffer_pages: 2,
        reserved: 0,
        digests: info.digests,
    };
    let q = call(
        &instance,
        OPEN_QUEUE,
        [0, &options as *const _ as u64, 0, 0],
    ) as u64;
    assert_eq!(q, 1);
    assert_eq!(call(&instance, BIND_IRQ, [q, 3, 0, 0]), 0);
    assert_eq!(call(&instance, REARM, [q, 0, 0, 0]), 1);
    let refs = Arc::strong_count(&h.pages[0]);
    let mut malformed = request_wire(&[0]);
    malformed.v0_f1 = [2];
    assert_eq!(submit(&instance, q, &malformed, 1), -(EINVAL as i64));
    assert_eq!(Arc::strong_count(&h.pages[0]), refs);
    assert_eq!(pop(&instance, q).1.return_count, 0);
    assert_eq!(
        submit(&instance, q, &request_wire(&[0, 0]), 1),
        -(EINVAL as i64)
    );
    assert_eq!(Arc::strong_count(&h.pages[0]), refs);
    let sequence = submit(&instance, q, &request_wire(&[0]), 10);
    assert_eq!(sequence, 1);
    assert_eq!(
        submit(&instance, q, &request_wire(&[]), 10),
        -(EINVAL as i64)
    );
    assert_eq!(
        submit(&instance, q, &request_wire(&[]), 11),
        -(EAGAIN as i64)
    );
    let request = REQUESTS.lock().unwrap().pop().unwrap();
    request.message().buffers[0]
        .write_bytes(0, &[8, 9])
        .unwrap();
    assert_eq!(&h.pages[0].bytes.lock().unwrap()[..2], &[8, 9]);
    request.finish(99);
    // A completed but unread request is no longer cancellable. Its reply survives.
    assert_eq!(
        call(&instance, CANCEL, [q, sequence as u64, 0, 0]),
        -(ENOENT as i64)
    );
    assert_eq!(h.notifications.load(Ordering::Relaxed), 1);
    assert_eq!(call(&instance, REARM, [q, 0, 0, 0]), 0);
    assert_eq!(
        call(&instance, TAKE_EVENTS, [q, 0, 0, 0]),
        (BUFFER_RETURNED | COMPLETION_AVAILABLE) as i64
    );
    assert_eq!(call(&instance, REARM, [q, 0, 0, 0]), 0); // queued records survive taking events
    h.fail_copy.store(true, Ordering::Relaxed);
    assert_eq!(pop(&instance, q).0, -(EFAULT as i64));
    h.fail_copy.store(false, Ordering::Relaxed);
    let (r, out) = pop(&instance, q);
    assert_eq!(r, 1);
    assert_eq!(out.tag, 10);
    assert_eq!(out.request, 1);
    assert_eq!(out.return_count, 1);
    assert_eq!(out.returns[0], 0);
    assert_eq!(out.reply_len, 8);
    assert_eq!(u64::from_le_bytes(out.reply[..8].try_into().unwrap()), 99);
    assert_eq!(
        call(&instance, TAKE_EVENTS, [q, 0, 0, 0]),
        CAPACITY_AVAILABLE as i64
    );
    assert_eq!(call(&instance, REARM, [q, 0, 0, 0]), 1);
    assert_eq!(submit(&instance, q, &request_wire(&[]), 11), 2);
    assert_eq!(call(&instance, CANCEL, [q, 2, 0, 0]), 0);
    let request = REQUESTS.lock().unwrap().pop().unwrap();
    assert!(request.is_cancelled());
    request.finish(5);
    assert_eq!(pop(&instance, q).1.error, RequestError::Cancelled as u32);
    assert_eq!(submit(&instance, q, &request_wire(&[]), 12), 3);
    drop(REQUESTS.lock().unwrap().pop());
    assert_eq!(
        pop(&instance, q).1.error,
        RequestError::BackendDropped as u32
    );
    assert_eq!(submit(&instance, q, &request_wire(&[0]), 13), 4);
    let (message, completer) = REQUESTS.lock().unwrap().pop().unwrap().into_parts();
    call(&instance, CLOSE_QUEUE, [q, 0, 0, 0]);
    assert_eq!(
        submit(&instance, q, &request_wire(&[]), 14),
        -(ESHUTDOWN as i64)
    );
    assert_eq!(call(&instance, RETIRE_QUEUE, [q, 0, 0, 0]), -(EBUSY as i64));
    completer.finish(5);
    assert_eq!(pop(&instance, q).1.error, RequestError::Cancelled as u32);
    assert_eq!(call(&instance, RETIRE_QUEUE, [q, 0, 0, 0]), -(EBUSY as i64));
    drop(message);
    assert_eq!(pop(&instance, q).1.return_count, 1);
    assert_eq!(call(&instance, RETIRE_QUEUE, [q, 0, 0, 0]), 0);
    assert_eq!(call(&instance, POP, [q, 0, 0, 0]), -(ENOENT as i64));
    let q2 = call(
        &instance,
        OPEN_QUEUE,
        [0, &options as *const _ as u64, 0, 0],
    ) as u64;
    assert_eq!(q2, 2);
    assert_eq!(submit(&instance, q2, &request_wire(&[0]), 20), 1);
    let request = REQUESTS.lock().unwrap().pop().unwrap();
    let weak = Arc::downgrade(&h.pages[0]);
    instance.detach();
    instance.detach();
    assert_eq!(DETACHED.load(Ordering::Relaxed), 1);
    drop(h); // Grant/mapping owner is gone; retained pages still service the lease.
    request.message().buffers[0].write_bytes(0, &[42]).unwrap();
    assert!(weak.upgrade().is_some());
    request.finish(0);
    assert!(weak.upgrade().is_none());
}

#[test]
fn concurrent_completion_batches_and_slot_acknowledgement() {
    let _test = TEST_LOCK.lock().unwrap();
    let h = Box::new(MockHost::new());
    // SAFETY: Test holds the mock host until instance detach.
    let instance = unsafe { Instance::new(&*h as *const _ as usize) }.unwrap();
    let mut registry = Registry::new().unwrap();
    registry.register(3, factory).unwrap();
    registry.attach(&instance, 3, 0, 0).unwrap();
    let options = QueueOptions {
        depth: 32,
        buffer_slots: 32,
        max_buffer_pages: 2,
        reserved: 0,
        digests: Digests {
            config: u32::DIGEST,
            request: Request::DIGEST,
            reply: u64::DIGEST,
        },
    };
    let q = call(
        &instance,
        OPEN_QUEUE,
        [0, &options as *const _ as u64, 0, 0],
    ) as u64;
    for slot in 0..20 {
        assert!(submit(&instance, q, &request_wire(&[slot]), slot as u64) > 0);
    }
    let requests = std::mem::take(&mut *REQUESTS.lock().unwrap());
    std::thread::scope(|scope| {
        for (index, request) in requests.into_iter().enumerate() {
            scope.spawn(move || request.finish(index as u64));
        }
    });
    // Returned is not Free until the receiver has acknowledged its return record.
    assert_eq!(
        submit(&instance, q, &request_wire(&[0]), 30),
        -(EAGAIN as i64)
    );
    let (r, first) = pop(&instance, q);
    assert_eq!(r, 1);
    assert_eq!(first.return_count, 16);
    assert_eq!(first.more_returns, 1);
    let (r, second) = pop(&instance, q);
    assert_eq!(r, 1);
    assert_eq!(second.return_count, 4);
    assert_eq!(second.more_returns, 0);
    let mut slots = first.returns.to_vec();
    slots.extend_from_slice(&second.returns[..4]);
    slots.sort_unstable();
    assert_eq!(slots, (0..20).collect::<Vec<_>>());
    let mut tags = vec![first.tag, second.tag];
    while let (1, out) = pop(&instance, q) {
        tags.push(out.tag);
    }
    tags.sort_unstable();
    assert_eq!(tags, (0..20).collect::<Vec<_>>());
    assert!(submit(&instance, q, &request_wire(&[0]), 30) > 0);
    let (message, completer) = REQUESTS.lock().unwrap().pop().unwrap().into_parts();
    completer.finish(30);
    assert_eq!(pop(&instance, q).0, 1); // Completion does not revoke a retained lease.
    assert_eq!(
        submit(&instance, q, &request_wire(&[0]), 31),
        -(EAGAIN as i64)
    );
    drop(message);
    let (r, returns) = pop(&instance, q);
    assert_eq!(r, 0);
    assert_eq!(returns.return_count, 1);
    instance.detach();
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_pipe_tenant_copy(
    _: u64,
    _: u64,
    _: usize,
    _: bool,
    _: *mut u64,
) -> usize {
    panic!("queue lifecycle tests must not invoke tenant pipe copy")
}

#[test]
fn prefix_pop_and_acknowledge_rearm_preserve_records_and_notifications() {
    let _test = TEST_LOCK.lock().unwrap();
    let host = Box::new(MockHost::new());
    // SAFETY: The mock remains live through detach; no services outlive this test.
    let instance = unsafe { Instance::new(&*host as *const _ as usize) }.unwrap();
    let mut registry = Registry::new().unwrap();
    registry.register(3, factory).unwrap();
    registry.attach(&instance, 3, 0, 0).unwrap();
    let mut info = DeviceInfo::default();
    assert_eq!(
        call(&instance, DISCOVER, [42, 0, &mut info as *mut _ as u64, 0]),
        0
    );
    let options = QueueOptions {
        depth: 1,
        buffer_slots: 1,
        max_buffer_pages: 1,
        reserved: 0,
        digests: info.digests,
    };
    let queue = call(
        &instance,
        OPEN_QUEUE,
        [0, &options as *const _ as u64, 0, 0],
    ) as u64;
    assert_eq!(call(&instance, BIND_IRQ, [queue, 3, 0, 0]), 0);
    assert_eq!(call(&instance, REARM, [queue, 1, 0, 0]), 1);
    assert_eq!(submit(&instance, queue, &request_wire(&[0]), 123), 1);
    let (message, completer) = REQUESTS.lock().unwrap().pop().unwrap().into_parts();
    completer.finish(99);
    // Acknowledging flags cannot hide an unread result.
    assert_eq!(call(&instance, REARM, [queue, 1, 0, 0]), 0);
    let mut out = PopOut {
        reply: [0xa5; MAX_WIRE_SIZE],
        ..PopOut::default()
    };
    let args = [queue, &mut out as *mut _ as u64, 1, 0];
    host.fail_copy.store(true, Ordering::Relaxed);
    assert_eq!(call(&instance, POP, args), -(EFAULT as i64));
    assert_eq!(call(&instance, REARM, [queue, 1, 0, 0]), 0);
    host.fail_copy.store(false, Ordering::Relaxed);
    assert_eq!(
        call(&instance, POP, [queue, args[1], 2, 0]),
        -(EINVAL as i64)
    );
    assert_eq!(call(&instance, POP, args), 1);
    assert_eq!(out.tag, 123);
    assert_eq!(out.reply_len, 8);
    assert_eq!(u64::from_le_bytes(out.reply[..8].try_into().unwrap()), 99);
    assert!(out.reply[8..].iter().all(|byte| *byte == 0xa5));
    assert_eq!(out.return_count, 0);
    assert_eq!(call(&instance, REARM, [queue, 1, 0, 0]), 1);
    let notifications = host.notifications.load(Ordering::Relaxed);
    // Returns arriving after rearm must notify even without another completion.
    drop(message);
    assert_eq!(
        host.notifications.load(Ordering::Relaxed),
        notifications + 1
    );
    assert_eq!(call(&instance, REARM, [queue, 1, 0, 0]), 0);
    assert_eq!(call(&instance, POP, args), 0);
    assert_eq!(out.return_count, 1);
    assert_eq!(out.returns[0], 0);
    assert_eq!(out.reply_len, 0);
    assert_eq!(call(&instance, REARM, [queue, 1, 0, 0]), 1);
    // Publication racing the combined check either prevents arming or notifies.
    for tag in 0..128 {
        assert!(submit(&instance, queue, &request_wire(&[]), tag) > 0);
        let request = REQUESTS.lock().unwrap().pop().unwrap();
        let notifications = host.notifications.load(Ordering::Relaxed);
        let armed = std::thread::scope(|scope| {
            scope.spawn(move || request.finish(tag));
            call(&instance, REARM, [queue, 1, 0, 0])
        });
        assert!(armed == 0 || host.notifications.load(Ordering::Relaxed) > notifications);
        assert_eq!(call(&instance, POP, args), 1);
        assert_eq!(out.tag, tag);
        assert_eq!(call(&instance, REARM, [queue, 1, 0, 0]), 1);
    }
    instance.detach();
}
