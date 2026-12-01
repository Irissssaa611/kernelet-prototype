// SPDX-License-Identifier: GPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/wait.h>
#include <unistd.h>

#include "../asterinas/fixture.h"
#include "sandbox.h"

enum {
	GRANT_BYTES = 4U << 20,
	PROGRESS_TIMEOUT_MS = 90000,
	CONSOLE_SCAN_INTERVAL_MS = 10,
	SCAN_BATCH_RECORDS = 32,
	EXIT_EVENT_TIMEOUT_MS = 5000
};

struct instance {
	unsigned int cpus;
	const char *marker, *archive;
	int fd;
	pid_t carrier[2];
	FILE *console;
	unsigned long sequence;
	unsigned long long last_heartbeat_tsc;
	int booted, cross_cpu, local_services, workload_completed, long_line;
};

static struct instance instances[] = {
	{ .cpus = 1, .marker = "one", .archive = "/one.cpio", .fd = -1 },
	{ .cpus = 2, .marker = "two", .archive = "/two.cpio.gz", .fd = -1 },
};
static int system_fd = -1, kind = -1;

static void cleanup(void)
{
	for (size_t i = 0; i < sizeof(instances) / sizeof(instances[0]); ++i) {
		struct instance *s = &instances[i];
		if (s->fd >= 0) {
			ioctl(s->fd, KLET_KILL, &(__u32){ 1 });
			for (unsigned int cpu = 0; cpu < s->cpus; ++cpu) {
				if (s->carrier[cpu] <= 0)
					continue;
				kill(s->carrier[cpu], SIGKILL);
				while (waitpid(s->carrier[cpu], NULL, 0) < 0 &&
				       errno == EINTR)
					continue;
			}
			close(s->fd);
		}
		if (s->console)
			fclose(s->console);
	}
	if (kind >= 0 &&
	    ioctl(system_fd, KLET_KIND_UNREGISTER, &(__u32){ kind }) < 0)
		sandbox_say("cleanup: unregister image: %s", strerror(errno));
	if (system_fd >= 0)
		close(system_fd);
}

static void require_sys(int ok, const char *operation)
{
	if (!ok) {
		int error = errno;
		sandbox_say("FAIL %s: %s", operation, strerror(error));
		exit(1);
	}
}

static __attribute__((format(printf, 2, 3))) void expect(int ok,
							 const char *fmt, ...)
{
	if (!ok) {
		char detail[512];
		va_list args;
		va_start(args, fmt);
		vsnprintf(detail, sizeof(detail), fmt, args);
		va_end(args);
		sandbox_say("FAIL %s", detail);
		exit(1);
	}
}

static void launch(struct instance *s)
{
	const char command[] = "rdinit=/test/init console=ttyS0 loglevel=warn";
	struct klet_create create = {
		.kind = kind,
		.nr_vcpus = s->cpus,
		.memory_initial = GRANT_BYTES,
		.memory_max = GRANT_BYTES,
		.max_tasks = 64,
		.cmdline = (unsigned long)command,
		.cmdline_len = sizeof(command) - 1,
	};
	struct sandbox_opts opts;
	char path[64];
	int output, archive;

	s->fd = ioctl(system_fd, KLET_CREATE, &create);
	require_sys(s->fd >= 0, "create sandbox");
	archive = open(s->archive, O_RDONLY | O_CLOEXEC);
	require_sys(archive >= 0, s->archive);
	require_sys(ioctl(s->fd, KLET_SET_INITRAMFS, &archive) == 0,
		    "configure boot archive");
	close(archive);
	snprintf(path, sizeof(path), "/%s.console", s->marker);
	output = open(path, O_CREAT | O_TRUNC | O_WRONLY | O_CLOEXEC, 0600);
	require_sys(output >= 0 && ioctl(s->fd, KLET_SET_CONSOLE, &output) == 0,
		    "attach sandbox console");
	close(output);
	s->console = fopen(path, "re");
	require_sys(s->console != NULL, "open console reader");

	sandbox_opts_init(&opts);
	start_carriers(s->fd, s->cpus, s->carrier, &opts);
}

static uintmax_t decimal(const char **cursor, const char *delimiter,
			 uintmax_t max)
{
	const char *start = *cursor;
	char *end;

	expect(*start >= '0' && *start <= '9', "expected decimal digits: %.80s",
	       start);
	errno = 0;
	uintmax_t value = strtoumax(start, &end, 10);
	expect(errno != ERANGE && value <= max,
	       "decimal value out of range: %.80s", start);
	size_t len = strlen(delimiter);
	expect(len ? strncmp(end, delimiter, len) == 0 : *end == 0,
	       "unexpected characters after decimal: %.80s", end);
	*cursor = end + len;
	return value;
}

static void check_guest_line(struct instance *s, const char *line)
{
	static const char console_prefix[] = "PORT console ";
	static const char boot_prefix[] = "PORT boot pid=1 marker=";
	static const char exchange_prefix[] = "PORT exchange ";
	static const char peak_prefix[] = "PORT complete peak_kB=";
	static const char alive_prefix[] = "PORT alive marker=";

	expect(!strstr(line, "FAIL") && !strstr(line, "panicked at"),
	       "%s workload: %.180s", s->marker, line);
	if (strncmp(line, console_prefix, sizeof(console_prefix) - 1) == 0) {
		const char *data = line + sizeof(console_prefix) - 1;
		size_t count = strspn(data, "x");
		expect(count == CONSOLE_PAYLOAD_BYTES &&
			       strcmp(data + count, " end") == 0,
		       "%s split console line: expected %d bytes and end marker, got %zu bytes",
		       s->marker, CONSOLE_PAYLOAD_BYTES, count);
		s->long_line = 1;
	} else if (strncmp(line, boot_prefix, sizeof(boot_prefix) - 1) == 0) {
		const char *marker = line + sizeof(boot_prefix) - 1;
		expect(strcmp(marker, s->marker) == 0,
		       "expected boot marker %s, got %s", s->marker, marker);
		s->booted = 1;
	} else if (strncmp(line, exchange_prefix,
			   sizeof(exchange_prefix) - 1) == 0) {
		char expected[64];
		snprintf(expected, sizeof(expected),
			 "%ssender=0 receiver=1 token=%d", exchange_prefix,
			 EXCHANGE_TOKEN);
		expect(s->cpus == 2 && strcmp(line, expected) == 0,
		       "%s: expected %s, got %.100s", s->marker, expected,
		       line);
		s->cross_cpu = 1;
	} else if (strcmp(line,
			  "PORT Unix sockets, IPv4/IPv6 loopback and tmpfs passed") ==
		   0) {
		s->local_services = 1;
	} else if (strncmp(line, peak_prefix, sizeof(peak_prefix) - 1) == 0) {
		const char *data = line + sizeof(peak_prefix) - 1;
		uintmax_t peak_kib = decimal(&data, "", GRANT_BYTES / 1024);
		expect(peak_kib > 0, "%s: expected a positive grant peak",
		       s->marker);
		expect(s->local_services,
		       "%s: local services workload did not report success",
		       s->marker);
		s->workload_completed = 1;
	} else if (strncmp(line, alive_prefix, sizeof(alive_prefix) - 1) == 0) {
		const char *data = line + sizeof(alive_prefix) - 1;
		char expected[32];
		snprintf(expected, sizeof(expected), "%s seq=", s->marker);
		size_t len = strlen(expected);
		expect(strncmp(data, expected, len) == 0,
		       "%s: unexpected heartbeat %.100s", s->marker, data);
		data += len;
		unsigned long seq = decimal(&data, " tsc=", ULONG_MAX);
		unsigned long long stamp = decimal(&data, "", ULLONG_MAX);
		expect(seq > s->sequence && stamp > s->last_heartbeat_tsc &&
			       stamp <= sample_tsc(),
		       "%s: invalid heartbeat seq=%lu TSC=%llu (last seq=%lu TSC=%llu)",
		       s->marker, seq, stamp, s->sequence,
		       s->last_heartbeat_tsc);
		s->sequence = seq;
		s->last_heartbeat_tsc = stamp;
	}
}

static void scan(struct instance *s, size_t max_records)
{
	char line[1024];
	long offset;

	clearerr(s->console);
	for (size_t i = 0; i < max_records; ++i) {
		offset = ftell(s->console);
		require_sys(offset >= 0, "console offset");
		if (!fgets(line, sizeof(line), s->console))
			break;
		if (!strchr(line, '\n')) {
			expect(feof(s->console), "%s: oversized console record",
			       s->marker);
			// A writer can be in the middle of this record when we hit EOF.
			expect(s->fd >= 0,
			       "%s: truncated final console record: %.100s",
			       s->marker, line);
			require_sys(!fseek(s->console, offset, SEEK_SET),
				    "rewind partial console record");
			break;
		}
		char *end = strchr(line, '\n');
		if (end > line && end[-1] == '\r')
			end--;
		*end = 0;
		if (*line)
			sandbox_say("%s | %s", s->marker, line);
		check_guest_line(s, line);
	}
	require_sys(!ferror(s->console), "read console");
}

static void await_progress(struct instance *s, unsigned long long after_tsc)
{
	unsigned long previous_seq = s->sequence;
	long long deadline_ms = now_ms() + PROGRESS_TIMEOUT_MS;
	struct pollfd pollfd = { .fd = s->fd, .events = POLLIN };

	do {
		scan(s, SCAN_BATCH_RECORDS);
		int ready = poll(&pollfd, 1, CONSOLE_SCAN_INTERVAL_MS);
		require_sys(ready >= 0, "poll sandbox");
		expect(ready == 0,
		       "%s: unexpected sandbox exit, poll events %#x",
		       s->marker, pollfd.revents);
		if (s->booted && s->workload_completed && s->long_line &&
		    (s->cpus == 1 || s->cross_cpu) &&
		    s->sequence > previous_seq &&
		    s->last_heartbeat_tsc > after_tsc)
			return;
	} while (now_ms() < deadline_ms);
	expect(0,
	       "%s: timeout (boot=%d, workload=%d, console=%d, exchange=%d, last heartbeat TSC=%llu, required after=%llu)",
	       s->marker, s->booted, s->workload_completed, s->long_line,
	       s->cross_cpu, s->last_heartbeat_tsc, after_tsc);
}

static void stop(struct instance *s)
{
	__u32 reason = 100 + s->cpus;
	struct klet_exit ended;
	struct pollfd pollfd = { .fd = s->fd, .events = POLLIN };

	require_sys(ioctl(s->fd, KLET_KILL, &reason) == 0, "kill sandbox");
	int ready = poll(&pollfd, 1, EXIT_EVENT_TIMEOUT_MS);
	require_sys(ready >= 0, "poll exit");
	expect(ready == 1 && (pollfd.revents & POLLIN),
	       "%s: expected exit event, got %#x", s->marker, pollfd.revents);
	ssize_t bytes = read(s->fd, &ended, sizeof(ended));
	require_sys(bytes >= 0, "read sandbox exit");
	expect(bytes == sizeof(ended), "%s: expected %zu-byte exit, got %zd",
	       s->marker, sizeof(ended), bytes);
	expect(ended.how == KLET_END_KILLED && ended.reason == reason,
	       "%s: expected kill reason %u, got how=%u reason=%u", s->marker,
	       reason, ended.how, ended.reason);
	for (unsigned int cpu = 0; cpu < s->cpus; ++cpu) {
		pid_t pid = s->carrier[cpu];
		int status;
		require_sys(waitpid(pid, &status, 0) == pid, "reap carrier");
		s->carrier[cpu] = 0;
		expect(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL,
		       "%s: carrier %d expected SIGKILL, got wait status %#x",
		       s->marker, pid, status);
	}
	close(s->fd);
	s->fd = -1;
	scan(s, SIZE_MAX);
	fclose(s->console);
	s->console = NULL;
}

int main(void)
{
	struct instance *first = &instances[0], *second = &instances[1];

	sandbox_who = "ASTER-TEST";
	expect(atexit(cleanup) == 0, "could not register fixture cleanup");
	system_fd = open_system();
	kind = register_kind(system_fd, "asterinas", "/asterinas.image");
	join_cgroup("/sys/fs/cgroup/aster-test");
	launch(first);
	await_progress(first, 0);
	launch(second);
	await_progress(second, 0);
	await_progress(first, sample_tsc());
	stop(first);
	// The next marker read must start after teardown on the shared TSC.
	// Buffered console output can have only an earlier sample.
	await_progress(second, sample_tsc());
	stop(second);
	require_sys(ioctl(system_fd, KLET_KIND_UNREGISTER, &(__u32){ kind }) ==
			    0,
		    "unregister image");
	kind = -1;
	close(system_fd);
	system_fd = -1;
	int refs = module_references("endovisor");
	expect(refs == 0, "expected zero module references, found %d", refs);
	sandbox_say("no carrier left (module references: 0)");
	sandbox_say(
		"PASS Asterinas workloads on 1 and 2 vCPUs, isolation and teardown");
	return 0;
}
