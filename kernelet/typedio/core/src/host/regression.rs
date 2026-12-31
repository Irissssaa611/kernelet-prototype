// SPDX-License-Identifier: MPL-2.0

//! Native regression coverage for guest copies and IRQ-side completion.

extern crate std;

use alloc::{boxed::Box, vec::Vec};
use core::{
    cell::{Cell, RefCell},
    ffi::c_void,
    sync::atomic::{AtomicBool, Ordering},
};
use std::sync::{Arc, Barrier, Mutex, mpsc};

use super::{AcceptedRequest, Attachment, Backend, Instance, Registry};
use crate::{Protocol, abi::*};

std::thread_local! {
    static SPIN_DEPTH: Cell<usize> = const { Cell::new(0) };
    static COPY_PAUSE: RefCell<Option<(Arc<Barrier>, Arc<Barrier>)>> = const { RefCell::new(None) };
    static ON_BLOCKED: RefCell<Option<mpsc::Sender<()>>> = const { RefCell::new(None) };
    static ON_COPY: RefCell<Option<AcceptedRequest<TestProtocol>>> = const { RefCell::new(None) };
}

static REQUESTS: Mutex<Vec<AcceptedRequest<TestProtocol>>> = Mutex::new(Vec::new());
static FAIL_COPY: AtomicBool = AtomicBool::new(false);
struct TestProtocol;
impl Protocol for TestProtocol {
    type Config = u32;
    type Request = u32;
    type Reply = u32;
    const ID: u64 = 73;
}

struct TestBackend;
impl Backend<TestProtocol> for TestBackend {
    fn handle(&self, request: AcceptedRequest<TestProtocol>) {
        REQUESTS.lock().unwrap().push(request);
    }
}

fn factory(id: u32, _: u32, _: u64) -> Result<Attachment, i32> {
    Attachment::new::<TestProtocol, _>(id, TestBackend, 7, 1)
}

#[test]
fn copies_allow_completion_and_faulted_pop_consumes_nothing() {
    let mut registry = Registry::new().unwrap();
    registry.register(1, factory).unwrap();
    // SAFETY: The mock handle is live until detach; this test has no carriers.
    let instance = unsafe { Instance::new(1) }.unwrap();
    let attachment = registry.attach(&instance, 1, 0, 0).unwrap();
    let mut info = DeviceInfo::default();
    assert_eq!(
        instance.service(
            0,
            DISCOVER,
            [TestProtocol::ID, 0, &mut info as *mut _ as u64, 0]
        ),
        0
    );
    let mut config = [0u8; 4];
    assert_eq!(
        instance.service(
            0,
            GET_CONFIG,
            [attachment as u64, config.as_mut_ptr() as u64, 4, 0]
        ),
        0
    );
    assert_eq!(u32::from_le_bytes(config), 7);
    let options = QueueOptions {
        depth: 2,
        buffer_slots: 0,
        max_buffer_pages: 1,
        reserved: 0,
        digests: info.digests,
    };
    let queue = instance.service(
        0,
        OPEN_QUEUE,
        [attachment as u64, &options as *const _ as u64, 0, 0],
    );
    assert!(queue > 0);
    let queue = queue as u64;
    let request = 9u32.to_le_bytes();
    for tag in [10, 20] {
        assert!(instance.service(0, SUBMIT, [queue, request.as_ptr() as u64, 4, tag]) > 0);
    }
    let mut requests = REQUESTS.lock().unwrap();
    let second = requests.pop().unwrap();
    requests.pop().unwrap().finish(11);
    drop(requests);
    ON_COPY.with(|pending| *pending.borrow_mut() = Some(second));
    FAIL_COPY.store(true, Ordering::Relaxed);
    let mut out = PopOut::default();
    let args = [queue, &mut out as *mut _ as u64, POP_PREFIX, 0];
    assert_eq!(instance.service(0, POP, args), -i64::from(EFAULT));
    FAIL_COPY.store(false, Ordering::Relaxed);
    assert_eq!(instance.service(0, POP, args), 1);
    assert_eq!(out.tag, 10);
    assert_eq!(u32::from_le_bytes(out.reply[..4].try_into().unwrap()), 11);
    assert_eq!(instance.service(0, POP, args), 1);
    assert_eq!(out.tag, 20);
    assert_eq!(u32::from_le_bytes(out.reply[..4].try_into().unwrap()), 22);
    assert_eq!(instance.service(0, POP, args), 0);
    // CLOSE must wait for the copy/commit transaction; completion may still
    // proceed on another CPU while POP is outside queue state.
    assert!(instance.service(0, SUBMIT, [queue, request.as_ptr() as u64, 4, 30]) > 0);
    REQUESTS.lock().unwrap().pop().unwrap().finish(33);
    let entered = Arc::new(Barrier::new(2));
    let resume = Arc::new(Barrier::new(2));
    std::thread::scope(|scope| {
        let popper = scope.spawn(|| {
            COPY_PAUSE.with(|pause| *pause.borrow_mut() = Some((entered.clone(), resume.clone())));
            let mut out = PopOut::default();
            let result =
                instance.service(0, POP, [queue, &mut out as *mut _ as u64, POP_PREFIX, 0]);
            assert_eq!(result, 1);
            assert_eq!(out.tag, 30);
            assert_eq!(out.error, 0);
            assert_eq!(u32::from_le_bytes(out.reply[..4].try_into().unwrap()), 33);
        });
        entered.wait();
        let (waiting, blocked) = mpsc::channel();
        let closer = scope.spawn(|| {
            ON_BLOCKED.with(|report| *report.borrow_mut() = Some(waiting));
            assert_eq!(instance.service(0, CLOSE_QUEUE, [queue, 0, 0, 0]), 0);
        });
        let observed = blocked.recv_timeout(std::time::Duration::from_secs(5));
        resume.wait();
        popper.join().unwrap();
        closer.join().unwrap();
        observed.expect("CLOSE did not serialize with the POP copy");
    });
    assert_eq!(instance.service(0, RETIRE_QUEUE, [queue, 0, 0, 0]), 0);
    instance.detach();
}

#[unsafe(no_mangle)]
extern "C" fn tio_c_lock_new(_: bool, _: u32) -> *mut c_void {
    Box::into_raw(Box::new(AtomicBool::new(false))).cast()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_lock_free(ptr: *mut c_void) {
    // SAFETY: Each lock has exactly one owner and no remaining guards.
    drop(unsafe { Box::from_raw(ptr.cast::<AtomicBool>()) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_lock(ptr: *mut c_void, sleeping: bool) -> usize {
    // SAFETY: Lock owner retains this allocation through its guard.
    let lock = unsafe { &*ptr.cast::<AtomicBool>() };
    while lock.swap(true, Ordering::Acquire) {
        ON_BLOCKED.with(|report| {
            if let Some(sender) = report.borrow_mut().take() {
                sender.send(()).unwrap();
            }
        });
        std::thread::yield_now();
    }
    if !sleeping {
        SPIN_DEPTH.with(|depth| depth.set(depth.get() + 1));
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_unlock(ptr: *mut c_void, sleeping: bool, _: usize) {
    if !sleeping {
        SPIN_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
    // SAFETY: Matches the acquisition on this retained lock.
    unsafe { &*ptr.cast::<AtomicBool>() }.store(false, Ordering::Release);
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_copy_from(_: usize, dst: *mut u8, src: u64, len: usize) -> i32 {
    SPIN_DEPTH.with(|depth| assert_eq!(depth.get(), 0, "copy under an IRQ-disabling lock"));
    // SAFETY: Tests pass initialized, sized input records.
    unsafe { core::ptr::copy_nonoverlapping(src as *const u8, dst, len) };
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_copy_to(_: usize, dst: u64, src: *const u8, len: usize) -> i32 {
    SPIN_DEPTH.with(|depth| assert_eq!(depth.get(), 0, "copy under an IRQ-disabling lock"));
    if let Some((entered, resume)) = COPY_PAUSE.with(|pause| pause.borrow_mut().take()) {
        entered.wait();
        resume.wait();
    }
    if let Some(request) = ON_COPY.with(|pending| pending.borrow_mut().take()) {
        request.finish(22);
    }
    if FAIL_COPY.load(Ordering::Relaxed) {
        return -EFAULT;
    }
    // SAFETY: Tests pass exclusive, sized output records.
    unsafe { core::ptr::copy_nonoverlapping(src, dst as *mut u8, len) };
    0
}

#[unsafe(no_mangle)]
extern "C" fn tio_c_notify(_: usize, _: u32, _: u32) {}
#[unsafe(no_mangle)]
extern "C" fn tio_c_pipe_tenant_copy(_: u64, _: u64, _: usize, _: bool, _: *mut u64) -> usize {
    panic!("unexpected tenant copy")
}
