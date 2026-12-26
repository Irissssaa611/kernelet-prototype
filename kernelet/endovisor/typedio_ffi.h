// SPDX-License-Identifier: GPL-2.0
#ifndef KLET_TYPEDIO_FFI_H
#define KLET_TYPEDIO_FFI_H

#include "typedio.h"

// Internal adapter helpers and C implementations called by Rust.
long klet_typedio_attach_kind(struct klet_inst *inst, u32 kind, u32 flags,
			      u64 argument);
long klet_typedio_block_attach(struct klet_inst *inst,
			       const struct klet_device *dev);
long klet_typedio_vsock_attach(struct klet_inst *inst,
			       const struct klet_device *dev);
struct work_struct;
void tio_c_queue_work(struct work_struct *work);
void tio_c_block_close(void *target);
void *tio_c_block_prepare(void *target, u32 operation, u64 offset, size_t bytes,
			  size_t vectors, void (*done)(void *, s64),
			  bool (*cancelled)(void *), void *data);
void tio_c_block_start(void *request, bool deferred);
void tio_c_block_cancel(void *request);
struct page;
void tio_c_block_vector(void *request, size_t index, struct page *page,
			u32 offset, u32 len);
void *tio_c_alloc(size_t size, size_t align);
void tio_c_free(void *ptr);
struct tio_lock;
struct tio_lock *tio_c_lock_new(bool sleeping, u32 class);
void tio_c_lock_free(struct tio_lock *lock);
int tio_c_grant_pin(struct klet_inst *inst, u64 paddr, u64 len, u32 max_pages,
		    struct page **out);
void tio_c_unpin(struct page **pages, size_t nr);
void tio_c_page_copy(struct page *page, size_t offset, void *bytes, size_t len,
		     bool write);
int tio_c_copy_from(struct klet_inst *inst, void *dst, u64 src, size_t len);
int tio_c_copy_to(struct klet_inst *inst, u64 dst, const void *src, size_t len);
void tio_c_notify(struct klet_inst *inst, u32 vcpu, u32 line);
int tio_c_defer(void (*run)(void *), void *data);
void __noreturn tio_c_panic(void);
size_t tio_c_pipe_tenant_copy(u64 host, u64 user, size_t len, bool write,
			      u64 *fault);
size_t tio_c_pipe_user_copy(u64 host, u64 user, size_t len, bool write);

struct tio_block_info;
void *tio_c_block_open(int fd, bool read_only, struct tio_block_info *info,
		       int *error);
unsigned long tio_c_lock(struct tio_lock *lock, bool sleeping);
void tio_c_unlock(struct tio_lock *lock, bool sleeping, unsigned long flags);
struct tio_vsock_wait;
void tio_c_vsock_wait_get(struct tio_vsock_wait *wait);
void tio_c_vsock_wait_put(struct tio_vsock_wait *wait);
void tio_c_vsock_wake(struct tio_vsock_wait *wait);

// Rust hostlib exports called by C.
enum tio_vsock_direction { TIO_VSOCK_READ, TIO_VSOCK_WRITE };
enum tio_vsock_address { TIO_VSOCK_LOCAL, TIO_VSOCK_PEER };
int tio_init(void);
void tio_exit(void);
unsigned long tio_instance_new(unsigned long inst);
s64 tio_attach(unsigned long handle, u32 kind, u32 flags, u64 argument);
void tio_detach(unsigned long handle);
s64 tio_service(unsigned long handle, u32 vcpu, u64 op, u64 a0, u64 a1, u64 a2,
		u64 a3);
s64 tio_vsock_open(unsigned long wait);
void tio_vsock_close(u64 id);
struct tio_vsock_connected;
s64 tio_vsock_connection(u64 id, struct tio_vsock_connected **out);
void tio_vsock_connection_put(struct tio_vsock_connected *connection);
void tio_vsock_abort(struct tio_vsock_connected *connection);
u32 tio_vsock_connected_poll(struct tio_vsock_connected *connection);
s64 tio_vsock_bind(u64 id, u32 port);
s64 tio_vsock_listen(u64 id, u32 backlog);
s64 tio_vsock_connect(u64 id, u32 cid, u32 port);
s64 tio_vsock_status(u64 id);
s64 tio_vsock_shutdown(u64 id, u32 how);
s64 tio_vsock_accept(u64 id, unsigned long wait, u32 *cid, u32 *port);
s64 tio_vsock_name(u64 id, enum tio_vsock_address kind, u32 *cid, u32 *port);
s64 tio_vsock_io(struct tio_vsock_connected *connection, u64 user, size_t len,
		 enum tio_vsock_direction direction);
s64 tio_vsock_request(struct tio_vsock_connected *connection, size_t len,
		      enum tio_vsock_direction direction);
u32 tio_vsock_poll(u64 id);

#endif
