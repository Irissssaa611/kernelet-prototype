// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <cpuid.h>
#include <fcntl.h>
#include <limits.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/mount.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/wait.h>

#include "../fixture.h"
#include "test.h"

static void wait_status(pid_t child, int expected)
{
	int status;

	require_sys(wait4(child, &status, 0, NULL) == child, "wait4 child");
	expect(WIFEXITED(status) && WEXITSTATUS(status) == expected,
	       "child %d: expected exit %d, got wait status %#x", child,
	       expected, status);
}

static void test_pku_disabled(void)
{
	unsigned int eax, ebx, ecx, edx;

	if (__get_cpuid_count(7, 0, &eax, &ebx, &ecx, &edx))
		expect(!(ecx & bit_OSPKE), "user protection keys are enabled");
}

static volatile sig_atomic_t user_timer_fired;

static void handle_user_timer(int signo)
{
	user_timer_fired = signo == SIGVTALRM;
}

static void test_user_ticks(void)
{
	struct sigaction action = { .sa_handler = handle_user_timer };
	struct itimerval timeout = { .it_value.tv_usec = 20000 };
	user_timer_fired = 0;
	sigemptyset(&action.sa_mask);
	require_sys(sigaction(SIGVTALRM, &action, NULL) == 0,
		    "install virtual timer handler");
	require_sys(setitimer(ITIMER_VIRTUAL, &timeout, NULL) == 0,
		    "arm virtual timer");
	while (!user_timer_fired) {
		// No syscalls: only time spent executing userspace can expire this timer.
	}
}

static void test_console(void)
{
	char long_line[CONSOLE_PAYLOAD_BYTES];
	memset(long_line, 'x', sizeof(long_line));
	write_all(1, "PORT console ", sizeof("PORT console ") - 1);
	write_all(1, long_line, sizeof(long_line));
	write_all(1, " end\n", sizeof(" end\n") - 1);
}

static void test_fork(void)
{
	const size_t page_size = 4096;
	const int flags = MAP_PRIVATE | MAP_ANONYMOUS;
	const int rw = PROT_READ | PROT_WRITE;
	pid_t child;

	void *exec = mmap(NULL, page_size, PROT_EXEC, flags, -1, 0);
	expect(exec == MAP_FAILED && errno == EINVAL,
	       "execute-only mmap: expected EINVAL, got %p (errno %d)", exec,
	       errno);

	volatile unsigned char *page =
		mmap(NULL, 2 * page_size, rw, flags, -1, 0);
	require_sys(page != MAP_FAILED, "private mapping");
	*page = 23;
	void *second = (void *)(page + page_size);
	page[page_size] = 31;
	int ret = mprotect(second, page_size, PROT_EXEC);
	expect(ret == -1 && errno == EINVAL,
	       "execute-only mprotect: expected EINVAL, got %d (errno %d)", ret,
	       errno);
	expect(page[page_size] == 31, "failed mprotect changed the page");
	page[page_size] = 37;

	// Fork with one writable page and one populated `PROT_NONE` page.
	require_sys(mprotect(second, page_size, PROT_NONE) == 0,
		    "protect second page before fork");
	child = fork();
	require_sys(child >= 0, "fork COW child");
	if (!child) {
		expect(*page == 23, "child COW byte: expected 23, got %u",
		       *page);
		*page = 49;
		expect(*page == 49, "child wrote 49 to private page, read %u",
		       *page);
		require_sys(mprotect(second, page_size, rw) == 0,
			    "restore child page after fork");
		expect(page[page_size] == 37, "child lost protected page data");
		page[page_size] = 53;
		expect(page[page_size] == 53, "child lost private write");
		_exit(0);
	}
	wait_status(child, 0);
	expect(*page == 23, "parent COW byte: expected 23, got %u", *page);
	require_sys(mprotect(second, page_size, PROT_READ) == 0,
		    "restore parent page after fork");
	expect(page[page_size] == 37,
	       "parent protected page: expected 37, got %u", page[page_size]);
	require_sys(munmap((void *)page, 2 * page_size) == 0,
		    "unmap private pages");
	execl("/missing", "missing", (char *)NULL);
	int exec_errno = errno;
	expect(exec_errno == ENOENT, "missing exec: expected ENOENT, got %s",
	       strerror(exec_errno));
}

static void test_local_services(void)
{
	pid_t child = fork();
	require_sys(child >= 0, "fork local services workload");
	if (!child) {
		execl("/bin/local-services", "local-services", (char *)NULL);
		require_sys(0, "exec local services workload");
	}
	wait_status(child, 0);
}

static void test_server(void)
{
	int in[2], out[2], err[2];
	unsigned char received[sizeof(output)], message[sizeof(diagnostic)];
	pid_t child;

	require_sys(pipe(in) == 0 && pipe(out) == 0 && pipe(err) == 0,
		    "server pipes");
	child = fork();
	require_sys(child >= 0, "fork server");
	if (!child) {
		require_sys(dup2(in[0], 0) == 0 && dup2(out[1], 1) == 1 &&
				    dup2(err[1], 2) == 2,
			    "server descriptors");
		close(in[0]);
		close(in[1]);
		close(out[0]);
		close(out[1]);
		close(err[0]);
		close(err[1]);
		execl("/bin/server", "server", (char *)NULL);
		require_sys(0, "exec server");
	}
	close(in[0]);
	close(out[1]);
	close(err[1]);
	write_all(in[1], payload, sizeof(payload));
	close(in[1]);
	read_all(out[0], received, sizeof(received));
	read_all(err[0], message, sizeof(message));
	expect_bytes("server stdout", received, output, sizeof(output));
	expect_bytes("server stderr", message, diagnostic, sizeof(diagnostic));
	require_sys(kill(child, SIGTERM) == 0, "send TERM to server");
	wait_status(child, 7);
	expect_eof(out[0], "server stdout");
	expect_eof(err[0], "server stderr");
	close(out[0]);
	close(err[0]);
}

static int current_cpu(void)
{
	unsigned int cpu;

	require_sys(syscall(SYS_getcpu, &cpu, NULL, NULL) == 0, "getcpu");
	expect(cpu < 2, "getcpu: expected CPU 0 or 1, got %u", cpu);
	return cpu;
}

struct report {
	int worker;
	int cpu;
	int token;
};

enum worker_role { UNUSED, SENDER, RECEIVER };

static void run_worker(int index, int gate, int report_fd,
		       const int token_pipe[2])
{
	struct report me = { .worker = index, .cpu = current_cpu() };
	struct pollfd ready = { .fd = gate, .events = POLLIN };
	enum worker_role role;
	cpu_set_t affinity;
	int status;

	// Pin the placement chosen at fork and keep this CPU busy while init
	// looks for a peer. A sleeping worker would make it appear idle again.
	CPU_ZERO(&affinity);
	CPU_SET(me.cpu, &affinity);
	require_sys(sched_setaffinity(0, sizeof(affinity), &affinity) == 0,
		    "retain worker placement");
	write_all(report_fd, &me, sizeof(me));
	do {
		status = poll(&ready, 1, 0);
	} while (status == 0 || (status < 0 && errno == EINTR));
	require_sys(status >= 0, "poll worker gate");
	read_all(gate, &role, sizeof(role));
	if (role == UNUSED)
		_exit(0);
	// Exercise process-clock accounting on both CPUs, including the AP, even
	// when PID 1 happened to start on the bootstrap CPU.
	test_user_ticks();
	record(1, "PORT virtual timer passed cpu=%d\n", current_cpu());
	if (role == SENDER) {
		int token = EXCHANGE_TOKEN;
		close(token_pipe[0]);
		me.cpu = current_cpu();
		write_all(token_pipe[1], &token, sizeof(token));
	} else {
		close(token_pipe[1]);
		expect(role == RECEIVER, "unexpected worker role %d", role);
		read_all(token_pipe[0], &me.token, sizeof(me.token));
		me.cpu = current_cpu();
	}
	write_all(report_fd, &me, sizeof(me));
	_exit(0);
}

// A worker owns its report pipe's only writer. Its exit is immediately
// observable as EOF, even while the parent is assigning other workers.
static struct report receive_report(int fd, pid_t worker)
{
	struct report reply;
	ssize_t count;
	do {
		count = read(fd, &reply, sizeof(reply));
	} while (count < 0 && errno == EINTR);
	require_sys(count >= 0, "read worker report");
	if (!count) {
		int status;
		require_sys(waitpid(worker, &status, 0) == worker,
			    "wait for failed worker");
		expect(0, "worker %d exited before reporting (wait status %#x)",
		       worker, status);
	}
	expect(count == sizeof(reply),
	       "worker %d: expected %zu report bytes, got %zd", worker,
	       sizeof(reply), count);
	return reply;
}

static void test_cross_cpu(void)
{
	enum { MAX_WORKERS = 16 };
	struct worker {
		pid_t pid;
		int command_fd;
		int report_fd;
	} workers[MAX_WORKERS];
	int token_pipe[2], chosen[2] = { -1, -1 };
	int n = 0;

	require_sys(pipe(token_pipe) == 0, "token pipe");
	while ((chosen[0] < 0 || chosen[1] < 0) && n < MAX_WORKERS) {
		int gate[2], reports[2];
		require_sys(pipe(gate) == 0 && pipe(reports) == 0,
			    "worker pipes");
		pid_t pid = fork();
		require_sys(pid >= 0, "fork worker");
		if (!pid) {
			close(gate[1]);
			close(reports[0]);
			for (int i = 0; i < n; i++) {
				close(workers[i].command_fd);
				close(workers[i].report_fd);
			}
			run_worker(n, gate[0], reports[1], token_pipe);
		}
		close(gate[0]);
		close(reports[1]);
		workers[n] = (struct worker){ .pid = pid,
					      .command_fd = gate[1],
					      .report_fd = reports[0] };
		struct report reply = receive_report(reports[0], pid);
		expect(reply.worker == n && (reply.cpu == 0 || reply.cpu == 1),
		       "worker %d placement: got worker %d, CPU %d", n,
		       reply.worker, reply.cpu);
		chosen[reply.cpu] = n++;
	}
	close(token_pipe[0]);
	close(token_pipe[1]);
	expect(chosen[0] >= 0 && chosen[1] >= 0,
	       "no worker on both CPUs after %d forks (CPU 0: %d, CPU 1: %d)",
	       n, chosen[0], chosen[1]);
	for (int i = 0; i < n; i++) {
		enum worker_role role = UNUSED;
		if (i == chosen[0])
			role = SENDER;
		else if (i == chosen[1])
			role = RECEIVER;
		write_all(workers[i].command_fd, &role, sizeof(role));
		close(workers[i].command_fd);
	}
	struct worker sender = workers[chosen[0]],
		      receiver = workers[chosen[1]];
	struct report sent = receive_report(sender.report_fd, sender.pid);
	struct report received =
		receive_report(receiver.report_fd, receiver.pid);
	expect(sent.cpu == 0 && received.cpu == 1 &&
		       received.token == EXCHANGE_TOKEN,
	       "expected token %d from CPU 0 to 1, got %d from %d to %d",
	       EXCHANGE_TOKEN, received.token, sent.cpu, received.cpu);
	for (int i = 0; i < n; i++) {
		close(workers[i].report_fd);
		wait_status(workers[i].pid, 0);
	}
	record(1, "PORT exchange sender=%d receiver=%d token=%d\n", sent.cpu,
	       received.cpu, received.token);
}

// Consume the PTY stream up to the first full match. Each marker is distinct
// from the command sent to the terminal, which may echo its input.
static void await_text(int master, const char *expected)
{
	char line[1024];
	size_t used = 0;
	for (;;) {
		char ch;
		read_all(master, &ch, 1);
		if (used == sizeof(line) - 1) {
			size_t keep = strlen(expected);
			memmove(line, line + used - keep, keep);
			used = keep;
		}
		line[used++] = ch;
		line[used] = 0;
		expect(!strstr(line, "PORT FAIL"),
		       "foreground utility failed before %s", expected);
		if (strstr(line, expected))
			return;
	}
}

static void send_command(int master, const char *text)
{
	write_all(master, text, strlen(text));
}

static void test_shell(void)
{
	int master, slave_num = -1, unlock = 0;
	struct winsize size = { .ws_row = 37, .ws_col = 103 };
	pid_t child;

	require_sys(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0,
		    "mount devtmpfs");
	require_sys(mkdir("/dev/pts", 0755) == 0 || errno == EEXIST,
		    "create devpts mountpoint");
	require_sys(mount("devpts", "/dev/pts", "devpts", 0, NULL) == 0,
		    "mount devpts");
	master = open("/dev/pts/ptmx", O_RDWR | O_NOCTTY);
	require_sys(master >= 0 && ioctl(master, TIOCGPTN, &slave_num) == 0 &&
			    ioctl(master, TIOCSPTLCK, &unlock) == 0,
		    "open guest PTY");
	child = fork();
	require_sys(child >= 0, "fork shell");
	if (!child) {
		char path[48];
		int slave;

		close(master);
		require_sys(setsid() >= 0, "create shell session");
		snprintf(path, sizeof(path), "/dev/pts/%d", slave_num);
		slave = open(path, O_RDWR | O_NOCTTY);
		require_sys(slave >= 0 && ioctl(slave, TIOCSCTTY, 0) == 0,
			    "acquire controlling terminal");
		for (int fd = 0; fd < 3; fd++)
			require_sys(dup2(slave, fd) == fd, "attach PTY slave");
		close(slave);
		require_sys(setenv("PS1", "PORT-PROMPT> ", 1) == 0,
			    "set shell prompt");
		execl("/bin/busybox", "busybox", "ash", "-i", (char *)NULL);
		require_sys(0, "exec interactive ash");
	}
	require_sys(ioctl(master, TIOCSWINSZ, &size) == 0, "resize PTY");
	await_text(master, "PORT-PROMPT> ");
	send_command(master, "/bin/foreground size\n");
	await_text(master, "GEOMETRY-37x103");
	await_text(master, "PORT-PROMPT> ");
	send_command(master, "/bin/foreground wait\n");
	await_text(master, "FOREGROUND-READY");
	send_command(master, "\003");
	await_text(master, "PORT-PROMPT> ");
	pid_t foreground = tcgetpgrp(master);
	require_sys(foreground >= 0, "read PTY foreground group");
	expect(foreground == child,
	       "expected shell %d in foreground after interrupt, got %d", child,
	       foreground);
	send_command(master, "printf 'CHILD-STATUS-%d\\n' $?\n");
	await_text(master, "CHILD-STATUS-130");
	send_command(master, "printf 'STILL-ALIVE-%d\\n' 29\n");
	await_text(master, "STILL-ALIVE-29");
	send_command(master, "exit 0\n");
	wait_status(child, 0);
	close(master);
}

static void read_marker(char marker[32])
{
	int fd = open("/marker", O_RDONLY);
	ssize_t count;

	require_sys(fd >= 0, "open filesystem marker");
	count = read(fd, marker, 31);
	require_sys(count >= 0, "read filesystem marker");
	expect(count > 0 && count < 31, "invalid filesystem marker length %zd",
	       count);
	marker[count] = 0;
	marker[strcspn(marker, "\n")] = 0;
	close(fd);
}

static unsigned long grant_peak(void)
{
	char line[128];
	unsigned long peak = 0, total = 0, available = ULONG_MAX, slab = 0;
	FILE *info;

	require_sys(mount("proc", "/proc", "proc", 0, NULL) == 0, "mount proc");
	info = fopen("/proc/meminfo", "r");
	require_sys(info != NULL, "open meminfo");
	while (fgets(line, sizeof(line), info)) {
		sscanf(line, "MemTotal: %lu kB", &total);
		sscanf(line, "MemFree: %lu kB", &available);
		sscanf(line, "Slab: %lu kB", &slab);
		sscanf(line, "KerneletGrantPeak: %lu kB", &peak);
	}
	require_sys(!ferror(info), "read /proc/meminfo");
	fclose(info);
	// Each 4 KiB grant page has a 64-byte slot in the reserved prefix.
	expect(total == GRANT_BYTES / 1024 * 63 / 64, "MemTotal %lu", total);
	expect(available < total && slab > 0 && slab <= peak &&
		       total - available <= peak && peak <= total,
	       "MemFree %lu Slab %lu KerneletGrantPeak %lu", available, slab,
	       peak);
	return peak;
}

int main(void)
{
	char marker[32];

	read_marker(marker);
	expect(getpid() == 1, "archive init: expected PID 1, got %d", getpid());
	record(1, "PORT boot pid=1 marker=%s\n", marker);
	test_console();
	test_user_ticks();
	record(1, "PORT virtual timer passed\n");
	test_pku_disabled();
	test_fork();
	record(1, "PORT fork COW and ENOENT passed\n");
	test_local_services();
	test_server();
	record(1, "PORT server passed\n");
	if (strcmp(marker, "two") == 0)
		test_cross_cpu();
	test_shell();
	record(1, "PORT shell passed\n");
	record(1, "PORT complete peak_kB=%lu\n", grant_peak());
	for (unsigned long seq = 1;; seq++) {
		unsigned long long stamp = sample_tsc();
		read_marker(marker);
		record(1, "PORT alive marker=%s seq=%lu tsc=%llu\n", marker,
		       seq, stamp);
		usleep(100000);
	}
}
