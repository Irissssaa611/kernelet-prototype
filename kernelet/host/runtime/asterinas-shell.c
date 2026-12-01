// SPDX-License-Identifier: GPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

#include "sandbox.h"

static int system_fd = -1, kind = -1, sandbox_fd = -1;
static pid_t carriers[KLET_MAX_VCPUS];
static struct termios saved_terminal;
static int terminal_is_raw;

static void check(int ok, const char *operation)
{
	if (!ok) {
		perror(operation);
		exit(1);
	}
}

static void cleanup(void)
{
	if (terminal_is_raw)
		tcsetattr(STDIN_FILENO, TCSANOW, &saved_terminal);
	if (sandbox_fd >= 0) {
		ioctl(sandbox_fd, KLET_KILL, &(__u32){ 1 });
		for (unsigned int i = 0; i < KLET_MAX_VCPUS; i++) {
			if (carriers[i] <= 0)
				continue;
			kill(carriers[i], SIGKILL);
			while (waitpid(carriers[i], NULL, 0) < 0 &&
			       errno == EINTR)
				continue;
		}
		close(sandbox_fd);
	}
	if (kind >= 0 &&
	    ioctl(system_fd, KLET_KIND_UNREGISTER, &(__u32){ kind }) < 0)
		perror("unregister Asterinas image");
	if (system_fd >= 0)
		close(system_fd);
}

// Keep partially accepted input until the guest consumes enough queue space.
// The carrier pidfd also wakes us if the carrier fails before joining the sandbox.
static void forward_input(unsigned int nr_vcpus)
{
	unsigned char input[256];
	size_t offset = 0, count = 0;
	struct pollfd fds[2 + KLET_MAX_VCPUS] = {
		{ .fd = STDIN_FILENO },
		{ .fd = sandbox_fd },
	};

	for (unsigned int i = 0; i < nr_vcpus; i++) {
		fds[2 + i].fd = syscall(SYS_pidfd_open, carriers[i], 0);
		check(fds[2 + i].fd >= 0, "open carrier pidfd");
		fds[2 + i].events = POLLIN;
	}

	for (;;) {
		fds[0].fd = count ? -1 : STDIN_FILENO;
		fds[0].events = POLLIN;
		fds[1].events = POLLIN | (count ? POLLOUT : 0);
		if (poll(fds, 2 + nr_vcpus, -1) < 0) {
			if (errno == EINTR)
				continue;
			check(0, "poll shell input");
		}
		if (fds[1].revents & (POLLIN | POLLHUP))
			break;
		for (unsigned int i = 0; i < nr_vcpus; i++)
			if (fds[2 + i].revents)
				goto done;
		if (fds[0].revents & (POLLIN | POLLHUP | POLLERR)) {
			ssize_t n = read(STDIN_FILENO, input, sizeof(input));
			if (n < 0 && errno == EINTR)
				continue;
			check(n >= 0, "read host terminal");
			if (!n) {
				check(ioctl(sandbox_fd, KLET_KILL,
					    &(__u32){ 1 }) == 0,
				      "stop disconnected sandbox");
				break;
			}
			offset = 0;
			count = n;
		}
		if (fds[1].revents & POLLOUT) {
			ssize_t n = write(sandbox_fd, input + offset, count);
			if (n < 0 && (errno == EINTR || errno == EAGAIN))
				continue;
			if (n < 0 && errno == EPIPE)
				break;
			check(n > 0, "write guest console input");
			offset += n;
			count -= n;
		}
	}
done:
	for (unsigned int i = 0; i < nr_vcpus; i++)
		close(fds[2 + i].fd);
}

// The serial UART can stall longer than the endovisor's output ring can
// absorb. Batch jobs spool their console to a fast Linux memfd while this
// thread copies it to the host serial log, including progress before a timeout.
struct batch_console {
	int fd;
	atomic_bool closed;
	int error;
};

static void *relay_output(void *arg)
{
	struct batch_console *console = arg;
	char buf[8192];
	off_t pos = 0, discarded = 0;

	for (;;) {
		bool closed = atomic_load(&console->closed);
		ssize_t n = pread(console->fd, buf, sizeof(buf), pos);

		if (n < 0 && errno == EINTR)
			continue;
		if (n < 0)
			goto error;
		if (!n) {
			if (closed)
				return NULL;
			usleep(20000);
			continue;
		}
		for (ssize_t i = 0; i < n;) {
			ssize_t written = write(STDOUT_FILENO, buf + i, n - i);

			if (written < 0 && errno == EINTR)
				continue;
			if (written <= 0) {
				if (!written)
					errno = EIO;
				goto error;
			}
			i += written;
		}
		pos += n;
		// Keep memory usage proportional to the unread output.
		if (pos - discarded >= (1 << 20)) {
			if (fallocate(console->fd,
				      FALLOC_FL_PUNCH_HOLE |
					      FALLOC_FL_KEEP_SIZE,
				      discarded, pos - discarded) < 0)
				goto error;
			discarded = pos;
		}
	}
error:
	console->error = errno;
	return NULL;
}

int main(void)
{
	char command[KLET_CMDLINE_MAX + 1] =
		"rdinit=/init console=ttyS0 loglevel=warn";
	struct klet_create create = {
		.nr_vcpus = 1,
		.memory_initial = 4 << 20,
		.memory_max = 64 << 20,
		.max_tasks = 256,
		.cmdline = (unsigned long)command,
	};
	struct sandbox_opts opts;
	struct batch_console spool = {};
	pthread_t relay;
	struct klet_exit ex;
	struct termios raw;
	int archive, output = STDOUT_FILENO, flags;

	const char *archive_path = "/shell.cpio";
	unsigned int memory_mib, interactive = 1;
	FILE *config = fopen("/asterinas.conf", "re");

	if (config) {
		check(fscanf(config, "%u %u %u %llu\n", &create.nr_vcpus,
			     &memory_mib, &interactive,
			     &create.max_tasks) == 4 &&
			      create.nr_vcpus > 0 &&
			      create.nr_vcpus <= KLET_MAX_VCPUS,
		      "read native workload resources");
		check(fgets(command, sizeof(command), config) &&
			      strchr(command, '\n'),
		      "read native kernel command line");
		command[strcspn(command, "\n")] = 0;
		fclose(config);
		create.memory_initial = create.memory_max = (__u64)memory_mib
							    << 20;
		archive_path = "/native.cpio";
	} else {
		check(errno == ENOENT, "open native workload config");
	}
	create.cmdline_len = strlen(command);

	sandbox_who = "asterinas-shell";
	atexit(cleanup);
	system_fd = open_system();
	kind = register_kind(system_fd, "asterinas", "/asterinas.image");
	join_cgroup("/sys/fs/cgroup/asterinas-shell");
	create.kind = kind;
	sandbox_fd = ioctl(system_fd, KLET_CREATE, &create);
	check(sandbox_fd >= 0, "create Asterinas sandbox");
	archive = open(archive_path, O_RDONLY | O_CLOEXEC);
	check(archive >= 0, archive_path);
	check(ioctl(sandbox_fd, KLET_SET_INITRAMFS, &archive) == 0,
	      "attach shell initramfs");
	close(archive);
	if (!interactive) {
		spool.fd = memfd_create("guest-console", MFD_CLOEXEC);
		check(spool.fd >= 0, "create console spool");
		output = spool.fd;
	}
	check(ioctl(sandbox_fd, KLET_SET_CONSOLE, &output) == 0,
	      "attach host console");
	flags = fcntl(sandbox_fd, F_GETFL);
	check(flags >= 0 && fcntl(sandbox_fd, F_SETFL, flags | O_NONBLOCK) == 0,
	      "configure nonblocking guest console input");

	if (interactive) {
		check(tcgetattr(STDIN_FILENO, &saved_terminal) == 0,
		      "read host terminal settings");
		raw = saved_terminal;
		cfmakeraw(&raw);
		// The guest serial driver emits LF. Preserve the outer terminal's
		// newline processing so each displayed line starts in column one.
		raw.c_oflag = saved_terminal.c_oflag;
		check(tcsetattr(STDIN_FILENO, TCSANOW, &raw) == 0,
		      "switch host terminal to raw mode");
		terminal_is_raw = 1;
	}

	sandbox_opts_init(&opts);
	start_carriers(sandbox_fd, create.nr_vcpus, carriers, &opts);
	if (interactive) {
		forward_input(create.nr_vcpus);
	} else {
		errno = pthread_create(&relay, NULL, relay_output, &spool);
		check(!errno, "start console relay");
	}
	wait_sandbox(sandbox_fd, carriers, create.nr_vcpus, &ex);
	for (unsigned int i = 0; i < create.nr_vcpus; i++) {
		while (waitpid(carriers[i], NULL, 0) < 0 && errno == EINTR)
			continue;
		carriers[i] = 0;
	}
	if (!interactive)
		sandbox_print_stats(&(struct sandbox){ .fd = sandbox_fd },
				    "finished");
	close(sandbox_fd);
	sandbox_fd = -1;
	if (!interactive) {
		// Closing the last sandbox descriptor flushes the endovisor ring.
		atomic_store(&spool.closed, true);
		errno = pthread_join(relay, NULL);
		check(!errno, "finish console relay");
		close(spool.fd);
		errno = spool.error;
		check(!errno, "relay batch console");
	}
	if (ex.how != KLET_END_EXITED) {
		sandbox_say(
			"sandbox terminated (how=%u reason=%#x message=%.*s)",
			ex.how, ex.reason, KLET_MESSAGE_LEN, ex.message);
		return 1;
	}
	return ex.code;
}
