// SPDX-License-Identifier: MPL-2.0

//! Host state-machine tests with process-local shims; no Linux module is loaded.

#![cfg(feature = "host")]
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use typed_io::{abi::*, host::*, *};

mod support;
use support::MockHost;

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
const TEST_DEVICE_KIND: u32 = 3;
const TEST_CONFIG: u32 = 7;
const QUEUE_LIMIT: usize = 2;
const TEST_IRQ_LINE: u64 = 3;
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
    Attachment::new::<TestProtocol, _>(id, TestBackend, TEST_CONFIG, QUEUE_LIMIT)
}

fn call(instance: &Arc<Instance>, op: u64, args: [u64; 4]) -> i64 {
    instance.service(0, op, args)
}

fn request_wire(slots: &[u32]) -> <Request as Message>::Wire {
    let mut wire = zero_wire::<Request>();
    wire.v0_f1 = [1];
    wire.v0_f0.len = (slots.len() as u32).to_le_bytes();
    for (desc, slot) in wire.v0_f0.values.iter_mut().zip(slots) {
        *desc = BufferDescriptor {
            paddr: PAGE_SIZE as u64,
            len: BLOCK_SECTOR_SIZE as u64,
            slot: *slot,
            access: ACCESS_WRITE,
        }
        .to_wire();
    }
    wire
}

fn submit(
    instance: &Arc<Instance>,
    queue: u64,
    wire: &<Request as Message>::Wire,
    tag: u64,
) -> i64 {
    call(
        instance,
        SUBMIT,
        [
            queue,
            wire as *const _ as u64,
            size_of::<<Request as Message>::Wire>() as u64,
            tag,
        ],
    )
}

fn pop(instance: &Arc<Instance>, queue: u64) -> (i64, PopOut) {
    let mut out = PopOut::default();
    let result = call(instance, POP, [queue, &mut out as *mut _ as u64, 0, 0]);
    (result, out)
}

/// A native instance whose route is detached before its mock storage is freed.
struct Fixture {
    instance: Arc<Instance>,
    host: Box<MockHost>,
    queue: u64,
    _test: TestGuard,
}

struct TestGuard {
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl TestGuard {
    fn new() -> Self {
        let guard = TEST_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        REQUESTS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
        REQUESTS.clear_poison();
        DETACHED.store(0, Ordering::Relaxed);
        Self { _guard: guard }
    }
}

impl Drop for TestGuard {
    fn drop(&mut self) {
        REQUESTS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
        REQUESTS.clear_poison();
        DETACHED.store(0, Ordering::Relaxed);
    }
}

struct DetachGuard(Arc<Instance>);
impl Drop for DetachGuard {
    fn drop(&mut self) {
        self.0.detach();
    }
}

impl Fixture {
    fn new() -> Self {
        let test = TestGuard::new();
        let host = Box::new(MockHost::new());
        // SAFETY: Drop detaches the route before dropping host storage.
        let instance = unsafe { Instance::new(&*host as *const _ as usize) }.unwrap();
        let mut fixture = Self {
            instance,
            host,
            queue: 0,
            _test: test,
        };
        let mut registry = Registry::new().unwrap();
        registry.register(TEST_DEVICE_KIND, factory).unwrap();
        registry
            .attach(&fixture.instance, TEST_DEVICE_KIND, 0, 0)
            .unwrap();
        let options = QueueOptions {
            depth: 1,
            buffer_slots: 2,
            max_buffer_pages: 2,
            reserved: 0,
            digests: Digests {
                config: u32::DIGEST,
                request: Request::DIGEST,
                reply: u64::DIGEST,
            },
        };
        fixture.queue = call(
            &fixture.instance,
            OPEN_QUEUE,
            [0, &options as *const _ as u64, 0, 0],
        ) as u64;
        assert_eq!(fixture.queue, 1);
        fixture
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.instance.detach();
        REQUESTS
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
    }
}

#[test]
fn discovery_reports_only_attached_devices() {
    let fixture = Fixture::new();
    let mut info = DeviceInfo::default();
    assert_eq!(
        call(
            &fixture.instance,
            DISCOVER,
            [TestProtocol::ID, 0, &mut info as *mut _ as u64, 0]
        ),
        0
    );
    assert_eq!(info.attachment, 0);
    assert_eq!(
        call(
            &fixture.instance,
            DISCOVER,
            [TestProtocol::ID, 1, &mut info as *mut _ as u64, 0]
        ),
        -(ENOENT as i64)
    );
}

#[test]
fn malformed_requests_roll_back_pins() {
    let fixture = Fixture::new();
    let refs = Arc::strong_count(&fixture.host.pages[0]);
    let mut malformed = request_wire(&[0]);
    malformed.v0_f1 = [2];
    assert_eq!(
        submit(&fixture.instance, fixture.queue, &malformed, 1),
        -(EINVAL as i64)
    );
    assert_eq!(Arc::strong_count(&fixture.host.pages[0]), refs);
    assert_eq!(pop(&fixture.instance, fixture.queue).1.return_count, 0);
    assert_eq!(
        submit(&fixture.instance, fixture.queue, &request_wire(&[0, 0]), 1),
        -(EINVAL as i64)
    );
    assert_eq!(Arc::strong_count(&fixture.host.pages[0]), refs);
}

#[test]
fn faulted_pop_preserves_completion_returns_and_credit() {
    let fixture = Fixture::new();
    let instance = &fixture.instance;
    let queue = fixture.queue;
    let host = &fixture.host;
    assert_eq!(call(instance, BIND_IRQ, [queue, TEST_IRQ_LINE, 0, 0]), 0);
    assert_eq!(call(instance, REARM, [queue, REARM_CHECK, 0, 0]), 1);
    let sequence = submit(instance, queue, &request_wire(&[0]), 10);
    assert_eq!(sequence, 1);
    assert_eq!(
        submit(instance, queue, &request_wire(&[]), 10),
        -(EINVAL as i64)
    );
    assert_eq!(
        submit(instance, queue, &request_wire(&[]), 11),
        -(EAGAIN as i64)
    );
    let request = REQUESTS.lock().unwrap().pop().unwrap();
    request.message().buffers[0]
        .write_bytes(0, &[8, 9])
        .unwrap();
    assert_eq!(&host.pages[0].bytes.lock().unwrap()[..2], &[8, 9]);
    request.finish(99);
    assert_eq!(
        call(instance, CANCEL, [queue, sequence as u64, 0, 0]),
        -(ENOENT as i64)
    );
    assert_eq!(host.notification_count(), 1);
    assert_eq!(
        call(instance, TAKE_EVENTS, [queue, TAKE_EVENTS_DISARM, 0, 0]),
        (BUFFER_RETURNED | COMPLETION_AVAILABLE) as i64
    );
    assert_eq!(call(instance, REARM, [queue, REARM_CHECK, 0, 0]), 0);
    host.fail_copy.store(true, Ordering::Relaxed);
    assert_eq!(pop(instance, queue).0, -(EFAULT as i64));
    host.fail_copy.store(false, Ordering::Relaxed);
    let (result, out) = pop(instance, queue);
    assert_eq!(result, 1);
    assert_eq!(
        (
            out.tag,
            out.request,
            out.return_count,
            out.returns[0],
            out.reply_len
        ),
        (10, 1, 1, 0, 8)
    );
    assert_eq!(u64::from_le_bytes(out.reply[..8].try_into().unwrap()), 99);
    assert_eq!(
        call(instance, TAKE_EVENTS, [queue, TAKE_EVENTS_DISARM, 0, 0]),
        CAPACITY_AVAILABLE as i64
    );
    assert_eq!(call(instance, REARM, [queue, REARM_CHECK, 0, 0]), 1);
}

#[test]
fn cancellation_and_backend_drop_complete_requests() {
    let fixture = Fixture::new();
    let instance = &fixture.instance;
    let queue = fixture.queue;
    let sequence = submit(instance, queue, &request_wire(&[]), 11);
    assert!(sequence > 0);
    assert_eq!(call(instance, CANCEL, [queue, sequence as u64, 0, 0]), 0);
    let request = REQUESTS.lock().unwrap().pop().unwrap();
    assert!(request.is_cancelled());
    request.finish(5);
    assert_eq!(pop(instance, queue).1.error, RequestError::Cancelled as u32);
    assert!(submit(instance, queue, &request_wire(&[]), 12) > 0);
    drop(REQUESTS.lock().unwrap().pop());
    assert_eq!(
        pop(instance, queue).1.error,
        RequestError::BackendDropped as u32
    );
}

#[test]
fn close_then_retire_waits_for_retained_leases() {
    let fixture = Fixture::new();
    let instance = &fixture.instance;
    let queue = fixture.queue;
    assert!(submit(instance, queue, &request_wire(&[0]), 13) > 0);
    let (message, completer) = REQUESTS.lock().unwrap().pop().unwrap().into_parts();
    assert_eq!(call(instance, CLOSE_QUEUE, [queue, 0, 0, 0]), 0);
    assert_eq!(
        submit(instance, queue, &request_wire(&[]), 14),
        -(ESHUTDOWN as i64)
    );
    assert_eq!(
        call(instance, RETIRE_QUEUE, [queue, 0, 0, 0]),
        -(EBUSY as i64)
    );
    completer.finish(5);
    assert_eq!(pop(instance, queue).1.error, RequestError::Cancelled as u32);
    assert_eq!(
        call(instance, RETIRE_QUEUE, [queue, 0, 0, 0]),
        -(EBUSY as i64)
    );
    drop(message);
    assert_eq!(pop(instance, queue).1.return_count, 1);
    assert_eq!(call(instance, RETIRE_QUEUE, [queue, 0, 0, 0]), 0);
    assert_eq!(call(instance, POP, [queue, 0, 0, 0]), -(ENOENT as i64));
}

#[test]
fn retained_pages_survive_detach() {
    let fixture = Fixture::new();
    assert!(submit(&fixture.instance, fixture.queue, &request_wire(&[0]), 20) > 0);
    let request = REQUESTS.lock().unwrap().pop().unwrap();
    let weak = Arc::downgrade(&fixture.host.pages[0]);
    fixture.instance.detach();
    fixture.instance.detach();
    assert_eq!(DETACHED.load(Ordering::Relaxed), 1);
    drop(fixture);
    request.message().buffers[0].write_bytes(0, &[42]).unwrap();
    assert!(weak.upgrade().is_some());
    request.finish(0);
    assert!(weak.upgrade().is_none());
}

#[test]
fn concurrent_completion_batches_and_slot_acknowledgement() {
    let _test = TestGuard::new();
    let host = Box::new(MockHost::new());
    // SAFETY: Test holds the mock host until instance detach.
    let instance = unsafe { Instance::new(&*host as *const _ as usize) }.unwrap();
    let _detach = DetachGuard(instance.clone());
    let mut registry = Registry::new().unwrap();
    registry.register(TEST_DEVICE_KIND, factory).unwrap();
    registry.attach(&instance, TEST_DEVICE_KIND, 0, 0).unwrap();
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
    let queue = call(
        &instance,
        OPEN_QUEUE,
        [0, &options as *const _ as u64, 0, 0],
    ) as u64;
    for slot in 0..20 {
        assert!(submit(&instance, queue, &request_wire(&[slot]), slot as u64) > 0);
    }
    let requests = std::mem::take(&mut *REQUESTS.lock().unwrap());
    std::thread::scope(|scope| {
        for (index, request) in requests.into_iter().enumerate() {
            scope.spawn(move || request.finish(index as u64));
        }
    });
    // Returned is not Free until the receiver has acknowledged its return record.
    assert_eq!(
        submit(&instance, queue, &request_wire(&[0]), 30),
        -(EAGAIN as i64)
    );
    let (result, first) = pop(&instance, queue);
    assert_eq!(result, 1);
    assert_eq!(first.return_count, 16);
    assert_eq!(first.more_returns, 1);
    let (result, second) = pop(&instance, queue);
    assert_eq!(result, 1);
    assert_eq!(second.return_count, 4);
    assert_eq!(second.more_returns, 0);
    let mut slots = first.returns.to_vec();
    slots.extend_from_slice(&second.returns[..4]);
    slots.sort_unstable();
    assert_eq!(slots, (0..20).collect::<Vec<_>>());
    let mut tags = vec![first.tag, second.tag];
    while let (1, out) = pop(&instance, queue) {
        tags.push(out.tag);
    }
    tags.sort_unstable();
    assert_eq!(tags, (0..20).collect::<Vec<_>>());
    assert!(submit(&instance, queue, &request_wire(&[0]), 30) > 0);
    let (message, completer) = REQUESTS.lock().unwrap().pop().unwrap().into_parts();
    completer.finish(30);
    assert_eq!(pop(&instance, queue).0, 1); // Completion does not revoke args retained lease.
    assert_eq!(
        submit(&instance, queue, &request_wire(&[0]), 31),
        -(EAGAIN as i64)
    );
    drop(message);
    let (result, returns) = pop(&instance, queue);
    assert_eq!(result, 0);
    assert_eq!(returns.return_count, 1);
    instance.detach();
}

#[test]
fn prefix_pop_and_acknowledge_rearm_preserve_records_and_notifications() {
    let _test = TestGuard::new();
    let host = Box::new(MockHost::new());
    // SAFETY: The mock remains live through detach; no services outlive this test.
    let instance = unsafe { Instance::new(&*host as *const _ as usize) }.unwrap();
    let _detach = DetachGuard(instance.clone());
    let mut registry = Registry::new().unwrap();
    registry.register(TEST_DEVICE_KIND, factory).unwrap();
    registry.attach(&instance, TEST_DEVICE_KIND, 0, 0).unwrap();
    let mut info = DeviceInfo::default();
    assert_eq!(
        call(
            &instance,
            DISCOVER,
            [TestProtocol::ID, 0, &mut info as *mut _ as u64, 0]
        ),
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
    assert_eq!(call(&instance, BIND_IRQ, [queue, TEST_IRQ_LINE, 0, 0]), 0);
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

#[test]
fn failed_test_fixture_cleans_up_and_allows_the_next_test() {
    let panic = std::panic::catch_unwind(|| {
        let fixture = Fixture::new();
        assert!(submit(&fixture.instance, fixture.queue, &request_wire(&[0]), 1) > 0);
        panic!("exercise cleanup with a retained request");
    });
    assert!(panic.is_err());
    let fixture = Fixture::new();
    assert!(REQUESTS.lock().unwrap().is_empty());
    assert_eq!(DETACHED.load(Ordering::Relaxed), 0);
    assert!(submit(&fixture.instance, fixture.queue, &request_wire(&[0]), 1) > 0);
    REQUESTS.lock().unwrap().pop().unwrap().finish(1);
    assert_eq!(pop(&fixture.instance, fixture.queue).0, 1);
}
