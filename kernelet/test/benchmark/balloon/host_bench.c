// SPDX-License-Identifier: GPL-2.0
// Outer-Linux driver for Kernelet balloon benchmarks.
#define _GNU_SOURCE

#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <termios.h>
#include <time.h>
#include <unistd.h>

#include "sandbox.h"

#define MAX_BENCH_SANDBOXES 4

struct bench_cfg {
	char mode[64];
	char cmdline[KLET_CMDLINE_MAX];
	unsigned int nr_sandboxes;
	unsigned int vcpus;
	unsigned int initial_mib;
	unsigned int max_mib;
	unsigned int shrink_mib;
	unsigned int shrink_delay_ms;
	unsigned int stagger_ms;
	unsigned long long max_tasks;
};

struct console_spool {
	int fd;
	int serial_fd;
	atomic_bool closed;
	atomic_bool marker_seen;
	char marker[64];
	int error;
};

static double mono_ms(struct timespec a, struct timespec b)
{
	return (double)(b.tv_sec - a.tv_sec) * 1000.0 +
	       (double)(b.tv_nsec - a.tv_nsec) / 1000000.0;
}

static unsigned long long read_u64_file(const char *path)
{
	char buf[64] = {};
	int fd = open(path, O_RDONLY | O_CLOEXEC);
	ssize_t n;

	if (fd < 0)
		return 0;
	n = read(fd, buf, sizeof(buf) - 1);
	close(fd);
	if (n <= 0)
		return 0;
	return strtoull(buf, NULL, 10);
}

static void enable_memory_controller(void)
{
	int fd = open("/sys/fs/cgroup/cgroup.subtree_control",
		      O_WRONLY | O_CLOEXEC);
	if (fd < 0)
		return;
	if (write(fd, "+memory\n", 8) < 0) {
		// Ignore when already enabled or unavailable.
	}
	close(fd);
}

static unsigned long long read_granted_bytes(int sb_fd)
{
	struct klet_stats st = {};

	if (ioctl(sb_fd, KLET_GET_STATS, &st) != 0)
		return 0;
	return st.memory_granted;
}

static void trigger_reclaim(const char *cg_dir, int sb_fd,
			    unsigned long long shrink_bytes, const char *tag)
{
	char reclaim_path[256], current_path[256], buf[64];
	unsigned long long granted_before, granted_after;
	unsigned long long cg_before, cg_after;
	struct timespec t0, t1;
	int fd, n, err = 0;
	ssize_t wr;

	snprintf(reclaim_path, sizeof(reclaim_path), "%s/memory.reclaim",
		 cg_dir);
	snprintf(current_path, sizeof(current_path), "%s/memory.current",
		 cg_dir);

	granted_before = read_granted_bytes(sb_fd);
	cg_before = read_u64_file(current_path);
	n = snprintf(buf, sizeof(buf), "%llu\n", shrink_bytes);

	clock_gettime(CLOCK_MONOTONIC, &t0);
	fd = open(reclaim_path, O_WRONLY | O_CLOEXEC);
	if (fd < 0) {
		err = errno;
		wr = -1;
	} else {
		wr = write(fd, buf, (size_t)n);
		if (wr < 0)
			err = errno;
		close(fd);
	}
	clock_gettime(CLOCK_MONOTONIC, &t1);

	granted_after = read_granted_bytes(sb_fd);
	cg_after = read_u64_file(current_path);
	printf("BENCH-RECLAIM tag=%s rc=%zd errno=%d reclaim_ms=%.3f "
	       "requested_kib=%llu granted_before_kib=%llu granted_after_kib=%llu "
	       "cg_before_kib=%llu cg_after_kib=%llu\n",
	       tag, wr, err, mono_ms(t0, t1), shrink_bytes >> 10,
	       granted_before >> 10, granted_after >> 10, cg_before >> 10,
	       cg_after >> 10);
	fflush(stdout);
}

static void *relay_output(void *arg)
{
	struct console_spool *spool = arg;
	char buf[8192];
	char tail[256] = {};
	size_t tail_len = 0;
	off_t pos = 0, discarded = 0;

	for (;;) {
		bool closed = atomic_load(&spool->closed);
		ssize_t n = pread(spool->fd, buf, sizeof(buf), pos);

		if (n < 0 && errno == EINTR)
			continue;
		if (n < 0) {
			spool->error = errno;
			return NULL;
		}
		if (!n) {
			if (closed)
				return NULL;
			usleep(5000);
			continue;
		}
		if (spool->marker[0] && !atomic_load(&spool->marker_seen)) {
			char window[sizeof(tail) + sizeof(buf)];
			size_t copy = (size_t)n;

			memcpy(window, tail, tail_len);
			memcpy(window + tail_len, buf, copy);
			window[tail_len + copy] = 0;
			if (strstr(window, spool->marker))
				atomic_store(&spool->marker_seen, true);
			if (tail_len + copy >= sizeof(tail) - 1) {
				size_t keep = sizeof(tail) - 1;
				memcpy(tail, window + tail_len + copy - keep,
				       keep);
				tail_len = keep;
			} else {
				tail_len += copy;
				memcpy(tail, window, tail_len);
			}
		}
		for (ssize_t i = 0; i < n;) {
			ssize_t written =
				write(spool->serial_fd, buf + i, n - i);
			if (written < 0 && errno == EINTR)
				continue;
			if (written <= 0) {
				spool->error = written ? errno : EIO;
				return NULL;
			}
			i += written;
		}
		pos += n;
		if (pos - discarded >= (1 << 20)) {
			if (fallocate(spool->fd,
				      FALLOC_FL_PUNCH_HOLE |
					      FALLOC_FL_KEEP_SIZE,
				      discarded, pos - discarded) < 0) {
				spool->error = errno;
				return NULL;
			}
			discarded = pos;
		}
	}
}

struct shrink_ctx {
	const struct bench_cfg *cfg;
	const char *cg_dir;
	struct sandbox *sb;
	struct console_spool *spool;
	atomic_bool stop;
};

static void *shrink_worker(void *arg)
{
	struct shrink_ctx *ctx = arg;
	unsigned long long shrink_bytes =
		(unsigned long long)ctx->cfg->shrink_mib << 20;
	int waited_ms = 0;

	while (!atomic_load(&ctx->spool->marker_seen) &&
	       !atomic_load(&ctx->stop) && waited_ms < 120000) {
		usleep(5000);
		waited_ms += 5;
	}
	if (atomic_load(&ctx->stop) || !atomic_load(&ctx->spool->marker_seen)) {
		fprintf(stderr, "host_bench: marker %s not seen\n",
			ctx->spool->marker);
		return NULL;
	}
	if (strcmp(ctx->cfg->mode, "inflate") == 0) {
		const char ack[] = "+\n";
		trigger_reclaim(ctx->cg_dir, ctx->sb->fd, shrink_bytes,
				"inflate");
		if (write(ctx->sb->fd, ack, 2) != 2)
			fprintf(stderr, "host_bench: failed sending ack: %s\n",
				strerror(errno));
	} else {
		msleep((int)ctx->cfg->shrink_delay_ms);
		if (!atomic_load(&ctx->stop))
			trigger_reclaim(ctx->cg_dir, ctx->sb->fd, shrink_bytes,
					ctx->cfg->mode);
	}
	return NULL;
}

static int run_one_sandbox(int sys_fd, int kind, unsigned int idx,
			   const struct bench_cfg *cfg, int serial_fd,
			   unsigned long long *peak_granted_out)
{
	struct klet_create create = {
		.kind = (unsigned int)kind,
		.nr_vcpus = cfg->vcpus,
		.memory_initial = (unsigned long long)cfg->initial_mib << 20,
		.memory_max = (unsigned long long)cfg->max_mib << 20,
		.max_tasks = cfg->max_tasks,
		.cmdline = (unsigned long)cfg->cmdline,
		.cmdline_len = (unsigned int)strlen(cfg->cmdline),
	};
	struct sandbox_opts opts;
	struct sandbox sb = { .fd = -1 };
	struct console_spool spool = {};
	struct shrink_ctx sctx = {};
	struct klet_exit ex = {};
	pthread_t relay, shrinker;
	bool use_shrink = cfg->shrink_mib > 0 && cfg->nr_sandboxes == 1;
	char cg_dir[64];
	struct timespec t0, t1;
	unsigned long long peak_granted = 0;

	snprintf(cg_dir, sizeof(cg_dir), "/sys/fs/cgroup/bench-%u", idx);
	join_cgroup(cg_dir);
	if (sandbox_create(&sb, sys_fd, &create) < 0) {
		fprintf(stderr, "host_bench: sandbox_create %u failed: %s\n",
			idx, strerror(errno));
		return 1;
	}
	if (sandbox_set_initramfs(&sb, "/native.cpio") != 0) {
		fprintf(stderr, "host_bench: set_initramfs %u failed\n", idx);
		sandbox_close(&sb);
		return 1;
	}
	spool.fd = memfd_create("guest-console", MFD_CLOEXEC);
	spool.serial_fd = serial_fd;
	if (use_shrink) {
		if (strcmp(cfg->mode, "inflate") == 0)
			snprintf(spool.marker, sizeof(spool.marker),
				 "BALLOON-BENCH-READY");
		else
			snprintf(spool.marker, sizeof(spool.marker),
				 "BALLOON-BENCH-WARM");
	}
	if (sandbox_set_output(&sb, spool.fd, -1) != 0) {
		fprintf(stderr, "host_bench: set_output %u failed\n", idx);
		close(spool.fd);
		sandbox_close(&sb);
		return 1;
	}

	sandbox_opts_init(&opts);
	clock_gettime(CLOCK_MONOTONIC, &t0);
	start_carriers(&sb, &opts);
	if (pthread_create(&relay, NULL, relay_output, &spool) != 0) {
		fprintf(stderr, "host_bench: pthread_create relay failed\n");
		return 1;
	}
	if (use_shrink) {
		sctx.cfg = cfg;
		sctx.cg_dir = cg_dir;
		sctx.sb = &sb;
		sctx.spool = &spool;
		if (pthread_create(&shrinker, NULL, shrink_worker, &sctx) !=
		    0) {
			fprintf(stderr,
				"host_bench: pthread_create shrinker failed\n");
			return 1;
		}
	}

	// Sample peak granted while the sandbox runs.
	while (!sandbox_exited(&sb, 100)) {
		unsigned long long cur = read_granted_bytes(sb.fd);
		if (cur > peak_granted)
			peak_granted = cur;
	}
	wait_sandbox(sb.fd, sb.pids, cfg->vcpus, &ex);
	clock_gettime(CLOCK_MONOTONIC, &t1);
	sandbox_reap(&sb);
	if (use_shrink) {
		atomic_store(&sctx.stop, true);
		pthread_join(shrinker, NULL);
	}
	sandbox_print_stats(&sb, "finished");
	sandbox_close(&sb);
	atomic_store(&spool.closed, true);
	pthread_join(relay, NULL);
	close(spool.fd);
	if (spool.error) {
		fprintf(stderr, "host_bench: relay error %d\n", spool.error);
		return 1;
	}
	if (peak_granted_out)
		*peak_granted_out = peak_granted;
	printf("BENCH-SANDBOX id=%u mode=%s wall_ms=%.3f peak_granted_kib=%llu how=%u code=%d\n",
	       idx, cfg->mode, mono_ms(t0, t1), peak_granted >> 10, ex.how,
	       ex.code);
	fflush(stdout);
	return ex.how == KLET_END_EXITED ? ex.code : 1;
}

static void read_config(struct bench_cfg *cfg)
{
	char line[512];
	FILE *f = fopen("/bench.conf", "re");

	if (!f) {
		perror("open /bench.conf");
		exit(1);
	}
	memset(cfg, 0, sizeof(*cfg));
	if (!fgets(line, sizeof(line), f)) {
		fprintf(stderr, "host_bench: empty /bench.conf\n");
		exit(1);
	}
	if (sscanf(line,
		   "mode=%63s nr_sandboxes=%u vcpus=%u initial_mib=%u "
		   "max_mib=%u shrink_mib=%u shrink_delay_ms=%u stagger_ms=%u "
		   "max_tasks=%llu",
		   cfg->mode, &cfg->nr_sandboxes, &cfg->vcpus,
		   &cfg->initial_mib, &cfg->max_mib, &cfg->shrink_mib,
		   &cfg->shrink_delay_ms, &cfg->stagger_ms,
		   &cfg->max_tasks) != 9) {
		fprintf(stderr, "host_bench: malformed header: %s", line);
		exit(1);
	}
	if (!fgets(cfg->cmdline, sizeof(cfg->cmdline), f)) {
		fprintf(stderr, "host_bench: missing cmdline\n");
		exit(1);
	}
	cfg->cmdline[strcspn(cfg->cmdline, "\n")] = 0;
	fclose(f);
}

int main(void)
{
	struct bench_cfg cfg;
	int sys_fd, kind, serial_fd, rc = 0;
	struct timespec t0, t1;

	sandbox_who = "host-bench";
	read_config(&cfg);
	enable_memory_controller();

	sys_fd = open_system();
	kind = register_kind(sys_fd, "asterinas", "/asterinas.image");
	serial_fd = open("/dev/ttyS2", O_WRONLY | O_NOCTTY | O_CLOEXEC);
	if (serial_fd < 0) {
		perror("open /dev/ttyS2");
		return 1;
	}

	if (cfg.nr_sandboxes == 1) {
		unsigned long long peak = 0;
		rc = run_one_sandbox(sys_fd, kind, 0, &cfg, serial_fd, &peak);
		printf("BENCH-DONE mode=%s rc=%d peak_cg_kib=%llu\n", cfg.mode,
		       rc, peak >> 10);
		fflush(stdout);
	} else {
		pid_t pids[MAX_BENCH_SANDBOXES] = {};
		unsigned long long peak_total_cg = 0;
		unsigned int running = 0;

		if (cfg.nr_sandboxes > MAX_BENCH_SANDBOXES)
			return 1;
		clock_gettime(CLOCK_MONOTONIC, &t0);
		for (unsigned int i = 0; i < cfg.nr_sandboxes; i++) {
			pid_t pid;

			if (i > 0 && cfg.stagger_ms > 0)
				msleep((int)cfg.stagger_ms);
			pid = fork();
			if (pid < 0) {
				perror("fork");
				rc = 1;
				break;
			}
			if (pid == 0) {
				int child_rc = run_one_sandbox(
					sys_fd, kind, i, &cfg, serial_fd, NULL);
				_exit(child_rc);
			}
			pids[i] = pid;
			running++;
		}
		while (running > 0) {
			unsigned long long total = 0;
			int status;

			for (unsigned int i = 0; i < cfg.nr_sandboxes; i++) {
				char path[64];
				snprintf(
					path, sizeof(path),
					"/sys/fs/cgroup/bench-%u/memory.current",
					i);
				total += read_u64_file(path);
			}
			if (total > peak_total_cg)
				peak_total_cg = total;
			for (unsigned int i = 0; i < cfg.nr_sandboxes; i++) {
				if (!pids[i])
					continue;
				if (waitpid(pids[i], &status, WNOHANG) ==
				    pids[i]) {
					if (!WIFEXITED(status) ||
					    WEXITSTATUS(status) != 0)
						rc = 1;
					pids[i] = 0;
					running--;
				}
			}
			usleep(100000);
		}
		clock_gettime(CLOCK_MONOTONIC, &t1);
		printf("BENCH-DONE mode=%s rc=%d total_wall_ms=%.3f peak_total_cg_kib=%llu\n",
		       cfg.mode, rc, mono_ms(t0, t1), peak_total_cg >> 10);
		fflush(stdout);
	}

	tcdrain(serial_fd);
	close(serial_fd);
	if (ioctl(sys_fd, KLET_KIND_UNREGISTER, &(__u32){ kind }) < 0)
		perror("unregister asterinas");
	close(sys_fd);
	return rc;
}
