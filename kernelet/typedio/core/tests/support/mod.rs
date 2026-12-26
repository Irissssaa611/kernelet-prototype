// SPDX-License-Identifier: MPL-2.0

//! Process-local C shims shared by native host, pipe and Vsock tests.

use std::{
    ffi::c_void,
    sync::{
        Arc, Barrier, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

use typed_io::abi::{EFAULT, EINVAL};

std::thread_local! {
    static SPIN_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub fn assert_unlocked() {
    SPIN_DEPTH.with(|depth| assert_eq!(depth.get(), 0, "guest copy or callback under IRQ lock"));
}

struct MockLock(AtomicBool);
#[unsafe(no_mangle)]
extern "C" fn tio_c_lock_new(_: bool, _: u32) -> *mut c_void {
    Box::into_raw(Box::new(MockLock(AtomicBool::new(false)))).cast()
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_lock_free(p: *mut c_void) {
    // SAFETY: Matches the unique allocation above, after all guards have ended.
    drop(unsafe { Box::from_raw(p.cast::<MockLock>()) });
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_lock(p: *mut c_void, sleeping: bool) -> usize {
    // SAFETY: Framework retains the lock during acquisition and release.
    let lock = unsafe { &*p.cast::<MockLock>() };
    while lock.0.swap(true, Ordering::Acquire) {
        std::thread::yield_now();
    }
    if !sleeping {
        SPIN_DEPTH.with(|depth| depth.set(depth.get() + 1));
    }
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_unlock(p: *mut c_void, sleeping: bool, _: usize) {
    if !sleeping {
        SPIN_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
    // SAFETY: Matches the guard's acquisition on this live lock.
    unsafe { &*p.cast::<MockLock>() }
        .0
        .store(false, Ordering::Release);
}

pub struct Page {
    pub bytes: Mutex<[u8; 4096]>,
}

pub struct MockHost {
    pub pages: Vec<Arc<Page>>,
    mapped: AtomicBool,
    pub fail_copy: AtomicBool,
    pub notifications: AtomicUsize,
    copy_pause: Mutex<Option<(Arc<Barrier>, Arc<Barrier>)>>,
}

impl MockHost {
    /// Pauses the next input copy, after a submission has reserved its record.
    // Each test binary compiles these shared helpers independently.
    #[allow(dead_code)]
    pub fn pause_next_copy(&self) -> (Arc<Barrier>, Arc<Barrier>) {
        let entered = Arc::new(Barrier::new(2));
        let resume = Arc::new(Barrier::new(2));
        *self.copy_pause.lock().unwrap() = Some((entered.clone(), resume.clone()));
        (entered, resume)
    }
    // Each test binary compiles these shared helpers independently.
    #[allow(dead_code)]
    pub fn notification_count(&self) -> usize {
        self.notifications.load(Ordering::Relaxed)
    }
    // Each test binary compiles these shared helpers independently.
    #[allow(dead_code)]
    pub fn new() -> Self {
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
            copy_pause: Mutex::new(None),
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
unsafe extern "C" fn tio_c_copy_from(handle: usize, dst: *mut u8, src: u64, len: usize) -> i32 {
    assert_unlocked();
    // SAFETY: Test keeps MockHost alive through all services and detach.
    let pause = unsafe { &*(handle as *const MockHost) }
        .copy_pause
        .lock()
        .unwrap()
        .take();
    if let Some((entered, resume)) = pause {
        entered.wait();
        resume.wait();
    }
    if src == 0 {
        return -EFAULT;
    }
    // SAFETY: Tests supply live private snapshots of the exact requested lengths.
    unsafe { std::ptr::copy_nonoverlapping(src as *const u8, dst, len) };
    0
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_copy_to(handle: usize, dst: u64, src: *const u8, len: usize) -> i32 {
    assert_unlocked();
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

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_pipe_user_copy(host: u64, user: u64, len: usize, write: bool) -> usize {
    assert_unlocked();
    if user == 0 {
        return 0;
    }
    // SAFETY: Tests supply live buffers; the pipe reserves the host range.
    unsafe {
        if write {
            std::ptr::copy_nonoverlapping(user as *const u8, host as *mut u8, len)
        } else {
            std::ptr::copy_nonoverlapping(host as *const u8, user as *mut u8, len)
        }
    };
    len
}

#[unsafe(no_mangle)]
unsafe extern "C" fn tio_c_pipe_tenant_copy(
    host: u64,
    user: u64,
    len: usize,
    write: bool,
    fault: *mut u64,
) -> usize {
    // SAFETY: Test supplies the fault output and valid buffers, as in the user-copy mock.
    unsafe {
        *fault = if user == 0 { 0 } else { u64::MAX };
        tio_c_pipe_user_copy(host, user, len, write)
    }
}
