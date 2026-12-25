// SPDX-License-Identifier: GPL-2.0
#ifndef KLET_TYPEDIO_H
#define KLET_TYPEDIO_H
#include <linux/types.h>
struct klet_inst;
struct klet_carrier;
void klet_typedio_carrier_online(struct klet_carrier *carrier);
void klet_typedio_carrier_offline(struct klet_carrier *carrier);
struct klet_device;
int klet_typedio_init(void);
void klet_typedio_exit(void);
long klet_typedio_attach(struct klet_inst *inst,
			 const struct klet_device __user *arg);
void klet_typedio_detach(struct klet_inst *inst);
long klet_typedio_block_attach(struct klet_inst *inst,
			       const struct klet_device *dev);
long klet_typedio_vsock_attach(struct klet_inst *inst,
			       const struct klet_device *dev);
struct work_struct;
void tio_c_queue_work(struct work_struct *work);
struct tio_block_info;
void *tio_c_block_open(int fd, bool read_only, struct tio_block_info *info,
		       int *error);
void tio_c_block_close(void *target);
void *tio_c_block_prepare(void *target, u32 operation, u64 offset, size_t bytes,
			  size_t vectors, void (*done)(void *, s64),
			  bool (*cancelled)(void *), void *data);
void tio_c_block_start(void *request, bool deferred);
void tio_c_block_cancel(void *request);
struct page;
void tio_c_block_vector(void *request, size_t index, struct page *page,
			u32 offset, u32 len);
struct tio_lock;
void *tio_c_alloc(size_t size, size_t align);
void tio_c_free(void *ptr);
void *tio_c_lock_new(bool sleeping);
void tio_c_lock_free(void *lock);
unsigned long tio_c_lock(struct tio_lock *lock, bool sleeping);
void tio_c_unlock(struct tio_lock *lock, bool sleeping, unsigned long flags);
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
void tio_c_print(const char *bytes, size_t len);
s64 klet_typedio_service(struct klet_inst *inst, u32 vcpu, u64 op, u64 a0,
			 u64 a1, u64 a2, u64 a3);
int tio_init(void);
void tio_exit(void);
unsigned long tio_instance_new(unsigned long inst);
s64 tio_attach(unsigned long handle, u32 kind, u32 flags, u64 argument);
void tio_detach(unsigned long handle);
s64 tio_service(unsigned long handle, u32 vcpu, u64 op, u64 a0, u64 a1, u64 a2,
		u64 a3);
int klet_typedio_vsock_init(void);
void klet_typedio_vsock_exit(void);
struct tio_vsock_wait;
void tio_c_vsock_wait_get(struct tio_vsock_wait *wait);
void tio_c_vsock_wait_put(struct tio_vsock_wait *wait);
void tio_c_vsock_wake(struct tio_vsock_wait *wait);
size_t tio_c_pipe_tenant_copy(u64 host, u64 user, size_t len, bool write,
			      u64 *fault);
size_t tio_c_pipe_user_copy(u64 host, u64 user, size_t len, bool write);
s64 tio_vsock_open(unsigned long wait);
void tio_vsock_close(u64 id);
void tio_vsock_abort(u64 id);
s64 tio_vsock_bind(u64 id, u32 port);
s64 tio_vsock_listen(u64 id, u32 backlog);
s64 tio_vsock_connect(u64 id, u32 cid, u32 port);
s64 tio_vsock_status(u64 id);
s64 tio_vsock_shutdown(u64 id, u32 how);
s64 tio_vsock_accept(u64 id, unsigned long wait, u32 *cid, u32 *port);
s64 tio_vsock_name(u64 id, bool peer, u32 *cid, u32 *port);
s64 tio_vsock_io(u64 id, u64 user, size_t len, bool write);
s64 tio_vsock_request(u64 id, size_t len, bool write);
u32 tio_vsock_poll(u64 id);
#endif
