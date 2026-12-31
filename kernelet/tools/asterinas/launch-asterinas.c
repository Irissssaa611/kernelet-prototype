// SPDX-License-Identifier: GPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <termios.h>
#include <unistd.h>

#include "launch-asterinas.h"
#include "klet_vsock.h"
#include "sandbox.h"

static int system_fd = -1, kind = -1;
static struct sandbox sb = { .fd = -1 };
static struct termios saved_terminal;
static int terminal_is_raw;
static volatile sig_atomic_t kill_fd = -1;
#define REQUESTED_KILL_REASON 0x56534f43u

// Enabled explicitly by callers that request signal-driven sandbox termination.
static void kill_handler(int signo)
{
	int saved_errno = errno;
	__u32 reason = REQUESTED_KILL_REASON;

	(void)signo;
	if (kill_fd >= 0)
		ioctl(kill_fd, KLET_KILL, &reason);
	errno = saved_errno;
}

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
	sandbox_close(&sb);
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
		{ .fd = sb.fd },
	};

	for (unsigned int i = 0; i < nr_vcpus; i++) {
		fds[2 + i].fd = syscall(SYS_pidfd_open, sb.pids[i], 0);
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
				check(ioctl(sb.fd, KLET_KILL, &(__u32){ 1 }) ==
					      0,
				      "stop disconnected sandbox");
				break;
			}
			offset = 0;
			count = n;
		}
		if (fds[1].revents & POLLOUT) {
			ssize_t n = write(sb.fd, input + offset, count);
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
	int serial_fd;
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
			ssize_t written =
				write(console->serial_fd, buf + i, n - i);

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

// `block_ro` applies to both disk backends, as `ASTER_BLOCK_RO` does.
static void attach_typedio_devices(const char *block, unsigned int block_ro,
				   unsigned int ramdisk_mib,
				   unsigned int vsock_cid)
{
	if (strcmp(block, "-")) {
		struct klet_device device = {
			.type = KLET_DEVICE_BLOCK,
			.flags = block_ro ? KLET_DEVICE_READONLY : 0,
		};
		int mode = (block_ro ? O_RDONLY : O_RDWR) | O_CLOEXEC;

		device.fd = open(block, mode | O_DIRECT);
		if (device.fd < 0 && (errno == EINVAL || errno == EOPNOTSUPP))
			device.fd = open(block, mode);
		check(device.fd >= 0, "open TypedIO block file");
		check(sandbox_attach_device(&sb, &device) >= 0,
		      "attach TypedIO block file");
		close(device.fd);
	}
	if (ramdisk_mib) {
		struct klet_device device = {
			.type = KLET_DEVICE_RAMDISK,
			.flags = block_ro ? KLET_DEVICE_READONLY : 0,
			.fd = -1,
			.ramdisk_bytes = ramdisk_mib << 20,
		};
		check(sandbox_attach_device(&sb, &device) >= 0,
		      "attach TypedIO RAM disk");
	}
	if (vsock_cid) {
		struct klet_device device = { .type = KLET_DEVICE_VSOCK,
					      .fd = -1,
					      .vsock_cid = vsock_cid };

		check(sandbox_attach_device(&sb, &device) >= 0,
		      "attach TypedIO vsock");
	}
}

int main(int argc, char **argv)
{
	bool kill_on_sigusr1 = argc == 2 &&
			       !strcmp(argv[1], "--kill-on-sigusr1");

	if (argc == 2 && !strcmp(argv[1], "--help")) {
		puts("Usage: launch-asterinas [--kill-on-sigusr1]; reads /asterinas.conf. SIGUSR1 requests KLET_KILL; a matching exit returns status 75.");
		return 0;
	}
	check(argc == 1 || kill_on_sigusr1, "launcher arguments");

	char command[KLET_CMDLINE_MAX + 1];
	struct klet_create create = { .cmdline = (unsigned long)command };
	struct sandbox_opts opts;
	struct batch_console spool = {};
	pthread_t relay;
	struct klet_exit ex;
	struct termios raw;
	int output = STDOUT_FILENO, flags;
	unsigned int memory_mib, initial_mib, interactive;
	unsigned int ramdisk_mib = 0, vsock_cid = 0, block_ro = 0;
	char block[4096] = "-";
	FILE *config = fopen("/asterinas.conf", "re");

	check(config != NULL, "open workload config");
	check(fscanf(config, "%u %u %u %llu %u\n", &create.nr_vcpus,
		     &memory_mib, &interactive, &create.max_tasks,
		     &initial_mib) == 5 &&
		      create.nr_vcpus > 0 && create.nr_vcpus <= KLET_MAX_VCPUS,
	      "read workload resources");
	check(fgets(command, sizeof(command), config) && strchr(command, '\n'),
	      "read kernel command line");
	command[strcspn(command, "\n")] = 0;
	int devices = fscanf(config, "%u %u %4095s %u", &ramdisk_mib,
			     &vsock_cid, block, &block_ro);
	check(devices == 4, "read device configuration");
	check(ramdisk_mib <= 1024 && block_ro <= 1 &&
		      (!vsock_cid || (vsock_cid >= KLET_VSOCK_CID_MIN_GUEST &&
				      vsock_cid != KLET_VSOCK_CID_ANY)),
	      "validate devices");
	fclose(config);
	create.memory_initial = (__u64)initial_mib << 20;
	create.memory_max = (__u64)memory_mib << 20;
	create.cmdline_len = strlen(command);

	sandbox_who = "launch-asterinas";
	atexit(cleanup);
	system_fd = open_system();
	kind = register_kind(system_fd, "asterinas", "/asterinas.image");
	join_cgroup("/sys/fs/cgroup/launch-asterinas");
	create.kind = kind;
	check(sandbox_create(&sb, system_fd, &create) >= 0,
	      "create Asterinas sandbox");
	attach_typedio_devices(block, block_ro, ramdisk_mib, vsock_cid);
	check(sandbox_set_initramfs(&sb, "/native.cpio") == 0,
	      "attach Asterinas initramfs");
	if (!interactive) {
		// Outer Linux printk messages on `ttyS0` can split a workload exit record.
		spool.serial_fd =
			open("/dev/ttyS2", O_WRONLY | O_NOCTTY | O_CLOEXEC);
		check(spool.serial_fd >= 0, "open batch console");
		spool.fd = memfd_create("guest-console", MFD_CLOEXEC);
		check(spool.fd >= 0, "create console spool");
		output = spool.fd;
	}
	check(sandbox_set_output(&sb, output, -1) == 0, "attach host console");
	flags = fcntl(sb.fd, F_GETFL);
	check(flags >= 0 && fcntl(sb.fd, F_SETFL, flags | O_NONBLOCK) == 0,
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

	if (kill_on_sigusr1) {
		struct sigaction action = { .sa_handler = kill_handler };
		sigemptyset(&action.sa_mask);
		kill_fd = sb.fd;
		check(!sigaction(SIGUSR1, &action, NULL),
		      "install requested kill handler");
	}
	sandbox_opts_init(&opts);
	start_carriers(&sb, &opts);
	if (interactive) {
		forward_input(create.nr_vcpus);
	} else {
		errno = pthread_create(&relay, NULL, relay_output, &spool);
		check(!errno, "start console relay");
	}
	wait_sandbox(sb.fd, sb.pids, create.nr_vcpus, &ex);
	sandbox_reap(&sb);
	if (!interactive)
		sandbox_print_stats(&sb, "finished");
	sandbox_close(&sb);
	if (!interactive) {
		// Closing the last sandbox descriptor flushes the endovisor ring.
		atomic_store(&spool.closed, true);
		errno = pthread_join(relay, NULL);
		check(!errno, "finish console relay");
		close(spool.fd);
		check(tcdrain(spool.serial_fd) == 0, "drain batch console");
		close(spool.serial_fd);
		errno = spool.error;
		check(!errno, "relay batch console");
	}
	if (kill_on_sigusr1 && ex.how == KLET_END_KILLED &&
	    ex.reason == REQUESTED_KILL_REASON) {
		return ASTER_EXIT_REQUESTED_KILL;
	}
	if (ex.how != KLET_END_EXITED) {
		sandbox_say(
			"sandbox terminated (how=%u reason=%#x message=%.*s)",
			ex.how, ex.reason, KLET_MESSAGE_LEN, ex.message);
		return 1;
	}
	return ex.code;
}
