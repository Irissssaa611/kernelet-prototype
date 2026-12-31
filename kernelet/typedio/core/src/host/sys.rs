// SPDX-License-Identifier: MPL-2.0

//! Private C ABI; all pointers here refer to host-owned records except copy endpoints.

use core::ffi::c_void;
unsafe extern "C" {
    pub fn tio_c_pipe_user_copy(host: u64, user: u64, len: usize, write: bool) -> usize;
    pub fn tio_c_alloc(size: usize, align: usize) -> *mut u8;
    pub fn tio_c_free(ptr: *mut u8);
    pub fn tio_c_lock_new(sleeping: bool, class: u32) -> *mut c_void;
    pub fn tio_c_lock_free(lock: *mut c_void);
    pub fn tio_c_lock(lock: *mut c_void, sleeping: bool) -> usize;
    pub fn tio_c_unlock(lock: *mut c_void, sleeping: bool, flags: usize);
    pub fn tio_c_grant_pin(
        inst: usize,
        paddr: u64,
        len: u64,
        max_pages: u32,
        out: *mut usize,
    ) -> i32;
    pub fn tio_c_unpin(pages: *const usize, nr: usize);
    pub fn tio_c_page_copy(page: usize, offset: usize, bytes: *mut u8, len: usize, write: bool);
    pub fn tio_c_copy_from(inst: usize, dst: *mut u8, src: u64, len: usize) -> i32;
    pub fn tio_c_copy_to(inst: usize, dst: u64, src: *const u8, len: usize) -> i32;
    pub fn tio_c_notify(inst: usize, vcpu: u32, line: u32);
    pub fn tio_c_defer(run: unsafe extern "C" fn(*mut c_void), data: *mut c_void) -> i32;
    pub fn tio_c_panic();
}

unsafe extern "C" {
    pub fn tio_c_pipe_tenant_copy(
        host: u64,
        user: u64,
        len: usize,
        write: bool,
        fault: *mut u64,
    ) -> usize;
}

#[repr(C)]
#[derive(Default)]
pub(super) struct TargetInfo {
    pub capacity: u64,
    pub logical_block_size: u32,
    pub flush_supported: u32,
}
unsafe extern "C" {
    pub fn tio_c_block_open(
        fd: i32,
        read_only: bool,
        info: *mut TargetInfo,
        error: *mut i32,
    ) -> *mut c_void;
    pub fn tio_c_block_close(target: *mut c_void);
    pub fn tio_c_block_prepare(
        target: *mut c_void,
        operation: u32,
        offset: u64,
        bytes: usize,
        vectors: usize,
        done: unsafe extern "C" fn(*mut c_void, i64),
        cancelled: unsafe extern "C" fn(*mut c_void) -> bool,
        data: *mut c_void,
    ) -> *mut c_void;
    pub fn tio_c_block_vector(
        request: *mut c_void,
        index: usize,
        page: usize,
        offset: u32,
        len: u32,
    );
    pub fn tio_c_block_start(request: *mut c_void, deferred: bool);
    pub fn tio_c_block_cancel(request: *mut c_void);
}
