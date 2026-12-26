// SPDX-License-Identifier: GPL-2.0
// File references and page-vector I/O for the trusted Rust block adapter.
#include <linux/blkdev.h>
#include <linux/cgroup.h>
#include <linux/cred.h>
#include <linux/file.h>
#include <linux/memcontrol.h>
#include <linux/refcount.h>
#include <linux/sizes.h>
#include <linux/stat.h>
#include <linux/uio.h>
#include "kernelet.h"
#include "typedio_ffi.h"

struct tio_block_target {
	u32 dio_mem_align;
	u32 dio_offset_align;
	struct file *file;
	const struct cred *cred;
};

struct tio_block_info {
	u64 capacity;
	u32 logical_block_size;
	u32 flush_supported;
};

// States of tio_block_request.inline_state.
enum {
	TIO_BLOCK_SUBMITTING, // read_iter or write_iter has not returned yet
	TIO_BLOCK_RETURNED, // it returned; the callback owns the request
	TIO_BLOCK_RETRY, // the callback asked the submitter to queue a retry
};

struct tio_block_request {
	struct work_struct work;
	struct kiocb iocb;
	struct iov_iter iter;
	struct mem_cgroup *memcg;
	const struct cred *cred;
	refcount_t refs;
	void (*done)(void *, s64);
	bool (*cancelled)(void *);
	void *data;
	u64 offset;
	size_t bytes;
	size_t vectors;
	u32 operation;
	// The inline attempt's hand-off between its submitter and its callback.
	atomic_t inline_state;
	bool nowait;
	bool direct;
	u32 dio_mem_align;
	bool write_started;
	struct bio_vec bvec[];
};

void *tio_c_block_open(int fd, bool read_only, struct tio_block_info *info,
		       int *error)
{
	struct tio_block_target *target;
	struct file *file = fget(fd);
	struct inode *inode;
	u32 alignment, dio_mem_align = 0, dio_offset_align = 0;
	u64 capacity;

	if (!file) {
		*error = -EBADF;
		return NULL;
	}
	inode = file_inode(file);
	if (!S_ISREG(inode->i_mode) && !S_ISBLK(inode->i_mode)) {
		*error = -EINVAL;
		goto fail;
	}
	if (!(file->f_mode & FMODE_READ) || !file->f_op->read_iter ||
	    (!read_only &&
	     (!(file->f_mode & FMODE_WRITE) || !file->f_op->write_iter))) {
		*error = -EACCES;
		goto fail;
	}
	// Positional writes must never acquire append semantics from the holder.
	if (!read_only && (file->f_flags & O_APPEND)) {
		*error = -EINVAL;
		goto fail;
	}
	if (S_ISBLK(inode->i_mode)) {
		struct block_device *bdev = file_bdev(file);

		capacity = bdev_nr_bytes(bdev);
		alignment = bdev_logical_block_size(bdev);
		dio_offset_align = alignment;
		dio_mem_align = max(alignment, bdev_dma_alignment(bdev) + 1);
		if (!read_only && bdev_read_only(bdev)) {
			*error = -EROFS;
			goto fail;
		}
	} else {
		struct kstat stat;

		capacity = i_size_read(inode);
		alignment = max_t(u32, SECTOR_SIZE, i_blocksize(inode));
		// Unknown DIO constraints mean buffered I/O, never a guessed alignment.
		if (!vfs_getattr(&file->f_path, &stat, STATX_DIOALIGN,
				 AT_STATX_SYNC_AS_STAT) &&
		    (stat.result_mask & STATX_DIOALIGN)) {
			dio_mem_align = stat.dio_mem_align;
			dio_offset_align = stat.dio_offset_align;
		}
	}
	if (!is_power_of_2(alignment) || alignment < SECTOR_SIZE ||
	    capacity > LLONG_MAX) {
		*error = -EINVAL;
		goto fail;
	}
	target = tio_c_alloc(sizeof(*target), __alignof__(*target));
	if (!target) {
		*error = -ENOMEM;
		goto fail;
	}
	target->dio_mem_align = dio_mem_align;
	target->dio_offset_align = dio_offset_align;
	target->file = file;
	target->cred = get_current_cred();
	info->capacity = round_down(capacity, SECTOR_SIZE);
	info->logical_block_size = alignment;
	info->flush_supported = file->f_op->fsync != NULL;
	return target;
fail:
	fput(file);
	return NULL;
}

void tio_c_block_close(void *opaque)
{
	struct tio_block_target *target = opaque;

	// fput defers the final release when called from an interrupt or kworker.
	fput(target->file);
	put_cred(target->cred);
	tio_c_free(target);
}

static void tio_block_put(struct tio_block_request *request)
{
	if (!refcount_dec_and_test(&request->refs))
		return;
	fput(request->iocb.ki_filp);
	put_cred(request->cred);
	if (request->memcg)
		css_put(&request->memcg->css);
	tio_c_free(request);
}

static void tio_block_finish(struct tio_block_request *request, long result)
{
	request->done(request->data, result);
	tio_block_put(request);
}

static void tio_block_complete(struct kiocb *iocb, long result)
{
	struct tio_block_request *request =
		container_of(iocb, struct tio_block_request, iocb);

	if (request->write_started)
		kiocb_end_write(iocb);
	// A NOWAIT bio that the block layer would have to split, or for which no
	// tag is free, ends with EAGAIN from its completion. Positional I/O can
	// be issued again in full, without NOWAIT, on a worker. The file may
	// still use the iterator until the submitter's call returns, so a retry
	// requested before that is queued by the submitter. Either way this
	// callback's reference becomes the worker's.
	if (request->nowait && result == -EAGAIN) {
		request->write_started = false;
		if (atomic_cmpxchg(&request->inline_state, TIO_BLOCK_SUBMITTING,
				   TIO_BLOCK_RETRY) != TIO_BLOCK_SUBMITTING)
			tio_c_queue_work(&request->work);
		return;
	}
	// Rust releases all leases before publishing the protocol completion.
	tio_block_finish(request, result);
}

// Returns false only when the nonblocking attempt must move to its worker.
static bool tio_block_start_write(struct tio_block_request *request,
				  bool nowait)
{
	struct file *file = request->iocb.ki_filp;

	if (!S_ISREG(file_inode(file)->i_mode))
		return true;
	if (nowait) {
		if (!sb_start_write_trylock(file_inode(file)->i_sb))
			return false;
		__sb_writers_release(file_inode(file)->i_sb, SB_FREEZE_WRITE);
	} else {
		kiocb_start_write(&request->iocb);
	}
	request->write_started = true;
	return true;
}

static void tio_block_issue(struct tio_block_request *request, bool nowait)
{
	struct file *file = request->iocb.ki_filp;
	bool write = request->operation == TIO_BLOCK_WRITE;
	long result;

	if (request->cancelled(request->data)) {
		tio_block_finish(request, -ECANCELED);
		return;
	}
	if (request->operation == TIO_BLOCK_FLUSH) {
		result = vfs_fsync(file, 0);
		tio_block_finish(request, result);
		return;
	}
	init_sync_kiocb(&request->iocb, file);
	request->iocb.ki_complete = tio_block_complete;
	request->iocb.ki_pos = request->offset;
	// f_flags can change after attach. Use positional semantics, no polling,
	// and only the direct-I/O mode selected for this submission attempt.
	request->iocb.ki_flags &=
		~(IOCB_APPEND | IOCB_HIPRI | IOCB_NOWAIT | IOCB_DIRECT);
	if (write)
		request->iocb.ki_flags |= IOCB_WRITE;
	if (request->direct)
		request->iocb.ki_flags |= IOCB_DIRECT;
	if (nowait)
		request->iocb.ki_flags |= IOCB_NOWAIT;
	iov_iter_bvec(&request->iter, write ? ITER_SOURCE : ITER_DEST,
		      request->bvec, request->vectors, request->bytes);
	request->write_started = false;
	request->nowait = nowait;
	atomic_set(&request->inline_state, TIO_BLOCK_SUBMITTING);
	result = rw_verify_area(write ? WRITE : READ, file,
				&request->iocb.ki_pos, request->bytes);
	if (result) {
		tio_block_finish(request, result);
		return;
	}
	if (write && !tio_block_start_write(request, nowait))
		goto defer;
	// A callback may run before read_iter/write_iter returns. The submitter's
	// reference keeps the kiocb, iterator and vectors alive across that race.
	refcount_inc(&request->refs);
	result =
		write ? file->f_op->write_iter(&request->iocb, &request->iter) :
			file->f_op->read_iter(&request->iocb, &request->iter);
	if (result == -EIOCBQUEUED) {
		// The callback may have run already and asked for a retry.
		if (nowait &&
		    atomic_cmpxchg(&request->inline_state, TIO_BLOCK_SUBMITTING,
				   TIO_BLOCK_RETURNED) == TIO_BLOCK_RETRY)
			tio_c_queue_work(&request->work);
		tio_block_put(request);
		return;
	}
	if (nowait && (result == -EAGAIN || result == -EOPNOTSUPP) &&
	    iov_iter_count(&request->iter) == request->bytes &&
	    request->iocb.ki_pos == request->offset) {
		if (request->write_started)
			kiocb_end_write(&request->iocb);
		request->write_started = false;
		tio_block_put(request); // Unused callback reference.
		goto defer;
	}
	// A synchronous result is final: only the cases above are retried.
	request->nowait = false;
	tio_block_complete(&request->iocb, result);
	tio_block_put(request);
	return;
defer:
	tio_c_queue_work(&request->work);
}

// Worker I/O uses the holder's attach-time credentials, including filesystem
// privilege-bit handling and LSM permission checks. Keep a separate reference
// until the execution scope ends: completion may already have freed request.
static void tio_block_run(struct tio_block_request *request, bool nowait)
{
	const struct cred *cred = get_cred(request->cred);
	const struct cred *previous = override_creds(cred);

	tio_block_issue(request, nowait);
	revert_creds(previous);
	put_cred(cred);
}

static void tio_block_work(struct work_struct *work)
{
	struct tio_block_request *request =
		container_of(work, struct tio_block_request, work);
	struct mem_cgroup *memcg = request->memcg;
	struct mem_cgroup *previous;

	// Completion may release the request before the worker restores its scope.
	if (memcg)
		css_get(&memcg->css);
	previous = set_active_memcg(memcg);
	tio_block_run(request, false);
	set_active_memcg(previous);
	if (memcg)
		css_put(&memcg->css);
}

void *tio_c_block_prepare(void *opaque, u32 operation, u64 offset, size_t bytes,
			  size_t vectors, void (*done)(void *, s64),
			  bool (*cancelled)(void *), void *data)
{
	struct tio_block_target *target = opaque;
	struct tio_block_request *request;

	// Rust bounds these values independently before reaching the adapter.
	if (operation > TIO_BLOCK_FLUSH || vectors > TIO_BLOCK_MAX_IO_VECTORS ||
	    bytes > TIO_BLOCK_MAX_REQUEST_BYTES || offset > LLONG_MAX - bytes)
		return NULL;
	request = tio_c_alloc(struct_size(request, bvec, vectors),
			      __alignof__(*request));
	if (!request)
		return NULL;
	INIT_WORK(&request->work, tio_block_work);
	request->iocb.ki_filp = get_file(target->file);
	request->cred = get_cred(target->cred);
	request->memcg = NULL;
#ifdef CONFIG_MEMCG
	request->memcg = current->active_memcg;
	if (request->memcg)
		css_get(&request->memcg->css);
#endif
	refcount_set(&request->refs, 1);
	request->done = done;
	request->cancelled = cancelled;
	request->data = data;
	request->offset = offset;
	request->bytes = bytes;
	request->vectors = vectors;
	request->operation = operation;
	request->dio_mem_align = target->dio_mem_align;
	request->direct = target->dio_mem_align && target->dio_offset_align &&
			  !(offset % target->dio_offset_align) &&
			  !(bytes % target->dio_offset_align);
	request->write_started = false;
	return request;
}

void tio_c_block_vector(void *opaque, size_t index, struct page *page,
			u32 offset, u32 len)
{
	struct tio_block_request *request = opaque;

	bvec_set_page(&request->bvec[index], page, len, offset);
	// Physical page bases are PAGE_SIZE aligned; larger constraints use workers.
	if (request->direct &&
	    (request->dio_mem_align > PAGE_SIZE ||
	     offset % request->dio_mem_align || len % request->dio_mem_align))
		request->direct = false;
}

// A request beyond the device's byte limit must be split by the block layer,
// which refuses to do so for `NOWAIT` I/O.
// Do not compare the page-vector count to `queue_max_segments()`: adjacent pages
// can merge into a single device segment, so that test would defer unsplit I/O.
// Let the `NOWAIT` attempt check the actual segment and boundary limits;
// the `EAGAIN` completion handshake retries requests that really need splitting.
static bool tio_block_needs_split(struct file *file,
				  const struct tio_block_request *request)
{
	struct request_queue *queue;

	if (!S_ISBLK(file_inode(file)->i_mode))
		return false;
	queue = bdev_get_queue(file_bdev(file));
	return request->bytes > (u64)queue_max_sectors(queue) << SECTOR_SHIFT;
}

void tio_c_block_start(void *opaque, bool deferred)
{
	struct tio_block_request *request = opaque;
	struct file *file = request->iocb.ki_filp;

	request->direct = request->direct &&
			  (READ_ONCE(file->f_flags) & O_DIRECT) &&
			  (file->f_mode & FMODE_CAN_ODIRECT);
	// NOWAIT prevents a carrier from waiting for cache writeback or DIO.
	// Unsupported or temporarily blocking direct I/O retries on reserved work.
	if (deferred || request->operation == TIO_BLOCK_FLUSH ||
	    !request->direct || !(file->f_mode & FMODE_NOWAIT) ||
	    tio_block_needs_split(file, request)) {
		tio_c_queue_work(&request->work);
		return;
	}
	tio_block_run(request, true);
}

void tio_c_block_cancel(void *opaque)
{
	struct tio_block_request *request = opaque;

	tio_block_finish(request, -ECANCELED);
}

long klet_typedio_block_attach(struct klet_inst *inst,
			       const struct klet_device *dev)
{
	long result;

	if (dev->fd < 0 || dev->reserved || dev->flags & ~KLET_DEVICE_READONLY)
		return -EINVAL;
	result = klet_typedio_attach_kind(inst, dev->type, dev->flags, dev->fd);
	return result;
}
