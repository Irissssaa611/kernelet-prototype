// SPDX-License-Identifier: GPL-2.0
// Trusted file adapter; routing, socket state and stream ownership live in Rust.
#include <linux/anon_inodes.h>
#include <linux/cgroup.h>
#include <linux/file.h>
#include <linux/fs.h>
#include <linux/memcontrol.h>
#include <linux/miscdevice.h>
#include <linux/ktime.h>
#include <linux/module.h>
#include <linux/poll.h>
#include <linux/refcount.h>
#include <linux/sched/signal.h>
#include <linux/slab.h>
#include <linux/uaccess.h>
#include "kernelet.h"
#include "typedio.h"
#include "uapi/klet_vsock.h"

// Maximum adaptive retry window, in microseconds; zero disables spinning.
static unsigned int vsock_spin_us = 20;
module_param(vsock_spin_us, uint, 0644);
MODULE_PARM_DESC(vsock_spin_us,
		 "Vsock spin limit in us (0 disables, capped at 50)");

struct tio_vsock_wait {
	wait_queue_head_t queue;
	atomic64_t sequence;
	refcount_t refs;
};
struct vsock_file {
	u64 socket;
	struct tio_vsock_wait *wait;
	atomic_t spin_us[2];
};
void tio_c_vsock_wait_get(struct tio_vsock_wait *wait)
{
	refcount_inc(&wait->refs);
}
void tio_c_vsock_wait_put(struct tio_vsock_wait *wait)
{
	if (refcount_dec_and_test(&wait->refs))
		kfree(wait);
}
void tio_c_vsock_wake(struct tio_vsock_wait *wait)
{
	atomic64_inc(&wait->sequence);
	wake_up_interruptible(&wait->queue);
}
size_t tio_c_pipe_user_copy(u64 host, u64 user, size_t len, bool write)
{
	if (write)
		return len - copy_from_user((void *)(unsigned long)host,
					    (void __user *)(unsigned long)user,
					    len);
	return len - copy_to_user((void __user *)(unsigned long)user,
				  (void *)(unsigned long)host, len);
}
static struct vsock_file *vsock_alloc(void)
{
	struct vsock_file *v = kzalloc(sizeof(*v), GFP_KERNEL_ACCOUNT);

	if (!v)
		return NULL;
	v->wait = kzalloc(sizeof(*v->wait), GFP_KERNEL_ACCOUNT);
	if (!v->wait) {
		kfree(v);
		return NULL;
	}
	atomic_set(&v->spin_us[0], 4);
	atomic_set(&v->spin_us[1], 4);
	init_waitqueue_head(&v->wait->queue);
	atomic64_set(&v->wait->sequence, 0);
	refcount_set(&v->wait->refs, 1);
	return v;
}
static void vsock_free(struct vsock_file *v)
{
	if (v->socket)
		tio_vsock_close(v->socket);
	tio_c_vsock_wait_put(v->wait);
	kfree(v);
}
static int vsock_wait(struct file *file, u64 sequence)
{
	struct vsock_file *v = file->private_data;

	if (file->f_flags & O_NONBLOCK)
		return -EAGAIN;
	return wait_event_interruptible(
		v->wait->queue, atomic64_read(&v->wait->sequence) != sequence);
}
static int vsock_open(struct inode *inode, struct file *file)
{
	struct vsock_file *v = vsock_alloc();
	s64 id;

	if (!v)
		return -ENOMEM;
	id = tio_vsock_open((unsigned long)v->wait);
	if (id < 0) {
		vsock_free(v);
		return id;
	}
	v->socket = id;
	file->private_data = v;
	return stream_open(inode, file);
}
static int vsock_release(struct inode *inode, struct file *file)
{
	vsock_free(file->private_data);
	return 0;
}
static ssize_t vsock_transfer(struct file *file, char __user *buf, size_t len,
			      bool write)
{
	struct vsock_file *v = file->private_data;
	s64 result;
	u64 sequence, start, deadline;
	u32 limit, window;
	bool blocking = !(file->f_flags & O_NONBLOCK);

	if (!len)
		return 0;
	for (;;) {
		result = tio_vsock_io(v->socket, (unsigned long)buf,
				      min_t(size_t, len, MAX_RW_COUNT), write);
		if (result != -EAGAIN && result != -EBUSY)
			break;
		limit = min(READ_ONCE(vsock_spin_us), 50U);
		window = min_t(u32, atomic_read(&v->spin_us[write]), limit);
		if (blocking && window && preemptible() && !need_resched() &&
		    !signal_pending(current)) {
			deadline = ktime_get_ns() + window * NSEC_PER_USEC;
			while (ktime_get_ns() < deadline && !need_resched() &&
			       !signal_pending(current)) {
				cpu_relax();
				result = tio_vsock_io(
					v->socket, (unsigned long)buf,
					min_t(size_t, len, MAX_RW_COUNT),
					write);
				if (result != -EAGAIN && result != -EBUSY) {
					atomic_set(&v->spin_us[write],
						   min(window + 2, limit));
					goto done;
				}
			}
			atomic_set(&v->spin_us[write], window / 2);
		}
		// Request samples readiness under the publication lock. A peer that
		// made progress since the failed copy increments this sequence now.
		// Nonblocking failures also request the next edge for epoll users.
		sequence = atomic64_read(&v->wait->sequence);
		result = tio_vsock_request(v->socket, len, write);
		if (result)
			break;
		start = ktime_get_ns();
		result = vsock_wait(file, sequence);
		if (result)
			break;
		if (ktime_get_ns() - start < limit * NSEC_PER_USEC)
			atomic_set(&v->spin_us[write],
				   min_t(u32,
					 atomic_read(&v->spin_us[write]) + 2,
					 limit));
	}
done:
	if (result == -EPIPE && write)
		send_sig(SIGPIPE, current, 0);
	return result;
}
static ssize_t vsock_read(struct file *file, char __user *buf, size_t len,
			  loff_t *offset)
{
	return vsock_transfer(file, buf, len, false);
}
static ssize_t vsock_write(struct file *file, const char __user *buf,
			   size_t len, loff_t *offset)
{
	return vsock_transfer(file, (char __user *)buf, len, true);
}
static __poll_t vsock_poll(struct file *file, poll_table *table)
{
	struct vsock_file *v = file->private_data;

	// Register before the Rust poll requests readiness, which can wake immediately.
	// Rust also remembers this poll for short-I/O and accept one-shot requests.
	poll_wait(file, &v->wait->queue, table);
	return tio_vsock_poll(v->socket);
}
static const struct file_operations vsock_fops;
static long vsock_accept(struct file *file, void __user *arg)
{
	struct vsock_file *listener = file->private_data;
	struct klet_vsock_accept a;
	struct vsock_file *v;
	struct file *accepted;
	u64 sequence;
	s64 id;
	int fd, error;

	if (copy_from_user(&a, arg, sizeof(a)))
		return -EFAULT;
	if (a.flags & ~(O_NONBLOCK | O_CLOEXEC))
		return -EINVAL;
	fd = get_unused_fd_flags(a.flags & O_CLOEXEC);
	if (fd < 0)
		return fd;
	v = vsock_alloc();
	if (!v) {
		error = -ENOMEM;
		goto put_fd;
	}
	for (;;) {
		sequence = atomic64_read(&listener->wait->sequence);
		id = tio_vsock_accept(listener->socket, (unsigned long)v->wait,
				      &a.peer.cid, &a.peer.port);
		if (id != -EAGAIN)
			break;
		error = vsock_wait(file, sequence);
		if (error)
			goto free_v;
	}
	if (id < 0) {
		error = id;
		goto free_v;
	}
	v->socket = id;
	accepted = anon_inode_getfile("klet-vsock", &vsock_fops, v,
				      O_RDWR | (a.flags & O_NONBLOCK));
	if (IS_ERR(accepted)) {
		error = PTR_ERR(accepted);
		tio_vsock_abort(v->socket);
		goto free_v;
	}
	stream_open(file_inode(accepted), accepted);
	a.fd = fd;
	if (copy_to_user(arg, &a, sizeof(a))) {
		tio_vsock_abort(v->socket);
		fput(accepted);
		error = -EFAULT;
		goto put_fd;
	}
	fd_install(fd, accepted);
	return 0;
free_v:
	vsock_free(v);
put_fd:
	put_unused_fd(fd);
	return error;
}
static long vsock_ioctl(struct file *file, unsigned int cmd, unsigned long raw)
{
	struct vsock_file *v = file->private_data;
	void __user *arg = (void __user *)raw;
	struct klet_vsock_addr address;
	u32 value;
	u64 sequence;
	s64 result;

	switch (cmd) {
	case KLET_VSOCK_BIND:
	case KLET_VSOCK_LISTEN:
	case KLET_VSOCK_SHUTDOWN:
		if (copy_from_user(&value, arg, sizeof(value)))
			return -EFAULT;
		if (cmd == KLET_VSOCK_BIND)
			return tio_vsock_bind(v->socket, value);
		if (cmd == KLET_VSOCK_LISTEN)
			return tio_vsock_listen(v->socket, value);
		return tio_vsock_shutdown(v->socket, value);
	case KLET_VSOCK_ACCEPT:
		return vsock_accept(file, arg);
	case KLET_VSOCK_CONNECT:
		if (copy_from_user(&address, arg, sizeof(address)))
			return -EFAULT;
		result =
			tio_vsock_connect(v->socket, address.cid, address.port);
		if (result == -EALREADY)
			result = tio_vsock_status(v->socket);
		while (result == -EINPROGRESS &&
		       !(file->f_flags & O_NONBLOCK)) {
			sequence = atomic64_read(&v->wait->sequence);
			result = tio_vsock_status(v->socket);
			if (result != -EINPROGRESS)
				break;
			result = vsock_wait(file, sequence);
			if (result)
				break;
			result = -EINPROGRESS;
		}
		return result;
	case KLET_VSOCK_GETNAME:
	case KLET_VSOCK_GETPEERNAME:
		result = tio_vsock_name(v->socket,
					cmd == KLET_VSOCK_GETPEERNAME,
					&address.cid, &address.port);
		if (result)
			return result;
		return copy_to_user(arg, &address, sizeof(address)) ? -EFAULT :
								      0;
	default:
		return -ENOTTY;
	}
}
static const struct file_operations vsock_fops = {
	.owner = THIS_MODULE,
	.open = vsock_open,
	.release = vsock_release,
	.read = vsock_read,
	.write = vsock_write,
	.poll = vsock_poll,
	.unlocked_ioctl = vsock_ioctl,
	.compat_ioctl = vsock_ioctl,
};
static struct miscdevice vsock_device = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = "klet-vsock",
	.fops = &vsock_fops,
	.mode = 0600,
};
int klet_typedio_vsock_init(void)
{
	return misc_register(&vsock_device);
}
void klet_typedio_vsock_exit(void)
{
	misc_deregister(&vsock_device);
}
long klet_typedio_vsock_attach(struct klet_inst *inst,
			       const struct klet_device *dev)
{
	struct cgroup_subsys_state *css;
	struct mem_cgroup *previous;
	long result;

	if (dev->fd != -1 || dev->flags || dev->value < 3 ||
	    dev->value == U32_MAX)
		return -EINVAL;
	css = cgroup_get_e_css(inst->cgrp, &memory_cgrp_subsys);
	previous = set_active_memcg(mem_cgroup_from_css(css));
	if (!inst->typedio)
		inst->typedio = tio_instance_new((unsigned long)inst);
	result = inst->typedio ?
			 tio_attach(inst->typedio, dev->type, 0, dev->value) :
			 -ENOMEM;
	set_active_memcg(previous);
	css_put(css);
	return result;
}
