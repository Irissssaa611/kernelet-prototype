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
#include "typedio_ffi.h"
#include "uapi/klet_vsock.h"

// Maximum adaptive retry window, in microseconds; zero disables spinning.
static unsigned int vsock_spin_us = TIO_VSOCK_SPIN_DEFAULT_US;
module_param(vsock_spin_us, uint, 0644);
MODULE_PARM_DESC(vsock_spin_us,
		 "Vsock spin limit in us (0 disables, capped at " __stringify(
			 TIO_VSOCK_SPIN_MAX_US) ")");

struct tio_vsock_wait {
	wait_queue_head_t queue;
	atomic64_t sequence;
	refcount_t refs;
};

struct klet_vsock_file {
	u64 socket;
	// Published once; file release consumes the retained Rust Arc.
	struct tio_vsock_connected *connection;
	struct tio_vsock_wait *wait;
	atomic_t spin_us
		[2]; // Adaptive window in microseconds, indexed by write direction.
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

static struct klet_vsock_file *klet_vsock_alloc(void)
{
	struct klet_vsock_file *v = kzalloc(sizeof(*v), GFP_KERNEL_ACCOUNT);

	if (!v)
		return NULL;
	v->wait = kzalloc(sizeof(*v->wait), GFP_KERNEL_ACCOUNT);
	if (!v->wait) {
		kfree(v);
		return NULL;
	}
	atomic_set(&v->spin_us[0], TIO_VSOCK_SPIN_INITIAL_US);
	atomic_set(&v->spin_us[1], TIO_VSOCK_SPIN_INITIAL_US);
	init_waitqueue_head(&v->wait->queue);
	atomic64_set(&v->wait->sequence, 0);
	refcount_set(&v->wait->refs, 1);
	return v;
}

// Retains a connection once, with no router lookup on established I/O.
// Concurrent first users may acquire references, but only one is published.
// File references exclude release until every borrowing operation has ended.
static s64 klet_vsock_connection(struct klet_vsock_file *v,
				 struct tio_vsock_connected **out)
{
	struct tio_vsock_connected *connection =
		smp_load_acquire(&v->connection);
	struct tio_vsock_connected *previous;
	s64 result;

	if (connection) {
		*out = connection;
		return 0;
	}
	result = tio_vsock_connection(v->socket, &connection);
	if (result)
		return result;
	previous = cmpxchg(&v->connection, NULL, connection);
	if (previous) {
		tio_vsock_connection_put(connection);
		connection = previous;
	}
	*out = connection;
	return 0;
}

static void klet_vsock_free(struct klet_vsock_file *v)
{
	if (v->socket)
		tio_vsock_close(v->socket);
	if (v->connection)
		tio_vsock_connection_put(v->connection);
	tio_c_vsock_wait_put(v->wait);
	kfree(v);
}

static int klet_vsock_wait(struct file *file, u64 sequence)
{
	struct klet_vsock_file *v = file->private_data;

	if (file->f_flags & O_NONBLOCK)
		return -EAGAIN;
	return wait_event_interruptible(
		v->wait->queue, atomic64_read(&v->wait->sequence) != sequence);
}

static int klet_vsock_open(struct inode *inode, struct file *file)
{
	struct klet_vsock_file *v;
	s64 id;

	if (READ_ONCE(THIS_MODULE->state) != MODULE_STATE_LIVE)
		return -ENODEV;
	v = klet_vsock_alloc();

	if (!v)
		return -ENOMEM;
	id = tio_vsock_open((unsigned long)v->wait);
	if (id < 0) {
		klet_vsock_free(v);
		return id;
	}
	v->socket = id;
	file->private_data = v;
	return stream_open(inode, file);
}

static int klet_vsock_release(struct inode *inode, struct file *file)
{
	klet_vsock_free(file->private_data);
	return 0;
}

static bool klet_vsock_would_block(s64 result)
{
	return result == -EAGAIN || result == -EBUSY;
}

static s64 klet_vsock_try_io(struct klet_vsock_file *vsock, char __user *buf,
			     size_t len, enum tio_vsock_direction direction)
{
	return tio_vsock_io(vsock->connection, (unsigned long)buf,
			    min_t(size_t, len, MAX_RW_COUNT), direction);
}

static s64 klet_vsock_spin(struct klet_vsock_file *vsock, char __user *buf,
			   size_t len, enum tio_vsock_direction direction,
			   u32 window, u32 limit)
{
	u64 deadline = ktime_get_ns() + window * NSEC_PER_USEC;
	s64 result = -EAGAIN;

	while (ktime_get_ns() < deadline && !need_resched() &&
	       !signal_pending(current)) {
		cpu_relax();
		result = klet_vsock_try_io(vsock, buf, len, direction);
		if (!klet_vsock_would_block(result)) {
			atomic_set(&vsock->spin_us[direction],
				   min(window + TIO_VSOCK_SPIN_STEP_US, limit));
			return result;
		}
	}
	atomic_set(&vsock->spin_us[direction], window / 2);
	return result;
}

static ssize_t klet_vsock_transfer(struct file *file, char __user *buf,
				   size_t len,
				   enum tio_vsock_direction direction)
{
	struct klet_vsock_file *v = file->private_data;
	struct tio_vsock_connected *connection;
	s64 result;
	u64 sequence, start;
	u32 limit, window;
	bool blocking = !(file->f_flags & O_NONBLOCK);

	if (!len)
		return 0;
	result = klet_vsock_connection(v, &connection);
	if (result)
		return result;
	for (;;) {
		result = klet_vsock_try_io(v, buf, len, direction);
		if (!klet_vsock_would_block(result))
			break;
		limit = min(READ_ONCE(vsock_spin_us),
			    (unsigned int)TIO_VSOCK_SPIN_MAX_US);
		window = min_t(u32, atomic_read(&v->spin_us[direction]), limit);
		if (blocking && window && preemptible() && !need_resched() &&
		    !signal_pending(current)) {
			result = klet_vsock_spin(v, buf, len, direction, window,
						 limit);
			if (!klet_vsock_would_block(result))
				break;
		}
		// Request samples readiness under the publication lock. A peer that
		// made progress since the failed copy increments this sequence now.
		// Nonblocking failures also request the next edge for epoll users.
		sequence = atomic64_read(&v->wait->sequence);
		result = tio_vsock_request(connection, len, direction);
		if (result)
			break;
		start = ktime_get_ns();
		result = klet_vsock_wait(file, sequence);
		if (result)
			break;
		if (ktime_get_ns() - start < limit * NSEC_PER_USEC)
			atomic_set(&v->spin_us[direction],
				   min_t(u32,
					 atomic_read(&v->spin_us[direction]) +
						 TIO_VSOCK_SPIN_STEP_US,
					 limit));
	}
	if (result == -EPIPE && direction == TIO_VSOCK_WRITE)
		send_sig(SIGPIPE, current, 0);
	return result;
}

static ssize_t klet_vsock_read(struct file *file, char __user *buf, size_t len,
			       loff_t *offset)
{
	return klet_vsock_transfer(file, buf, len, TIO_VSOCK_READ);
}

static ssize_t klet_vsock_write(struct file *file, const char __user *buf,
				size_t len, loff_t *offset)
{
	return klet_vsock_transfer(file, (char __user *)buf, len,
				   TIO_VSOCK_WRITE);
}

static __poll_t klet_vsock_poll(struct file *file, poll_table *table)
{
	struct klet_vsock_file *v = file->private_data;
	struct tio_vsock_connected *connection;

	// Register before the Rust poll requests readiness, which can wake immediately.
	// Rust also remembers this poll for short-I/O and accept one-shot requests.
	poll_wait(file, &v->wait->queue, table);
	if (!klet_vsock_connection(v, &connection))
		return tio_vsock_connected_poll(connection);
	return tio_vsock_poll(v->socket);
}

static const struct file_operations klet_vsock_fops;
static long klet_vsock_accept(struct file *file, void __user *arg)
{
	struct klet_vsock_file *listener = file->private_data;
	struct klet_vsock_accept a;
	struct klet_vsock_file *v;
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
	v = klet_vsock_alloc();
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
		error = klet_vsock_wait(file, sequence);
		if (error)
			goto free_v;
	}
	if (id < 0) {
		error = id;
		goto free_v;
	}
	v->socket = id;
	error = klet_vsock_connection(v, &v->connection);
	if (error)
		goto free_v;
	accepted = anon_inode_getfile("klet-vsock", &klet_vsock_fops, v,
				      O_RDWR | (a.flags & O_NONBLOCK));
	if (IS_ERR(accepted)) {
		error = PTR_ERR(accepted);
		tio_vsock_abort(v->connection);
		goto free_v;
	}
	stream_open(file_inode(accepted), accepted);
	a.fd = fd;
	if (copy_to_user(arg, &a, sizeof(a))) {
		tio_vsock_abort(v->connection);
		fput(accepted);
		error = -EFAULT;
		goto put_fd;
	}
	fd_install(fd, accepted);
	return 0;
free_v:
	klet_vsock_free(v);
put_fd:
	put_unused_fd(fd);
	return error;
}

static long klet_vsock_connect(struct file *file, void __user *arg)
{
	struct klet_vsock_file *vsock = file->private_data;
	struct klet_vsock_addr address;
	struct tio_vsock_connected *connection;
	u64 sequence;
	s64 result;

	if (copy_from_user(&address, arg, sizeof(address)))
		return -EFAULT;
	result = tio_vsock_connect(vsock->socket, address.cid, address.port);
	if (!result)
		return klet_vsock_connection(vsock, &connection);
	if (result != -EINPROGRESS && result != -EALREADY)
		return result;
	for (;;) {
		sequence = atomic64_read(&vsock->wait->sequence);
		result = tio_vsock_status(vsock->socket);
		if (!result)
			return klet_vsock_connection(vsock, &connection);
		if (result != -EINPROGRESS || (file->f_flags & O_NONBLOCK))
			return result;
		result = klet_vsock_wait(file, sequence);
		if (result)
			return result;
	}
}

static long klet_vsock_ioctl(struct file *file, unsigned int cmd,
			     unsigned long raw)
{
	struct klet_vsock_file *v = file->private_data;
	void __user *arg = (void __user *)raw;
	struct klet_vsock_addr address;
	u32 value;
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
		return klet_vsock_accept(file, arg);
	case KLET_VSOCK_CONNECT:
		return klet_vsock_connect(file, arg);
	case KLET_VSOCK_GETNAME:
	case KLET_VSOCK_GETPEERNAME:
		result = tio_vsock_name(v->socket,
					cmd == KLET_VSOCK_GETPEERNAME ?
						TIO_VSOCK_PEER :
						TIO_VSOCK_LOCAL,
					&address.cid, &address.port);
		if (result)
			return result;
		return copy_to_user(arg, &address, sizeof(address)) ? -EFAULT :
								      0;
	default:
		return -ENOTTY;
	}
}

static const struct file_operations klet_vsock_fops = {
	.owner = THIS_MODULE,
	.open = klet_vsock_open,
	.release = klet_vsock_release,
	.read = klet_vsock_read,
	.write = klet_vsock_write,
	.poll = klet_vsock_poll,
	.unlocked_ioctl = klet_vsock_ioctl,
	.compat_ioctl = klet_vsock_ioctl,
};

static struct miscdevice klet_vsock_device = {
	.minor = MISC_DYNAMIC_MINOR,
	.name = "klet-vsock",
	.fops = &klet_vsock_fops,
	.mode = 0600,
};

int klet_typedio_vsock_init(void)
{
	return misc_register(&klet_vsock_device);
}

void klet_typedio_vsock_exit(void)
{
	misc_deregister(&klet_vsock_device);
}

long klet_typedio_vsock_attach(struct klet_inst *inst,
			       const struct klet_device *dev)
{
	long result;

	if (dev->fd != -1 || dev->flags ||
	    dev->vsock_cid < KLET_VSOCK_CID_MIN_GUEST ||
	    dev->vsock_cid == KLET_VSOCK_CID_ANY)
		return -EINVAL;
	if (inst->typedio_vsock_attached)
		return -EBUSY;
	result = klet_typedio_attach_kind(inst, dev->type, dev->flags,
					  dev->vsock_cid);
	if (result >= 0)
		inst->typedio_vsock_attached = true;
	return result;
}
