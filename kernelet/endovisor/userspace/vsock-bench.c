// SPDX-License-Identifier: MPL-2.0
// Benchmark wire protocol: a raw ordered byte stream, no header or framing.
// Source sends byte (absolute_offset % 251), then `SHUT_WR`.
// Sink verifies that pattern, reads until EOF, and closes without a response.
// Echo returns every byte unchanged, in order, then closes on EOF.
// Roundtrip exchanges one complete message before sending the next,
// then sends `SHUT_WR` and expects EOF.
// Message size affects local calls only.
// Pair source with sink; roundtrip with echo.
// `--bytes` is an exact bound; `--seconds` is checked between messages.
// All reports go to stderr; PASS requires clean EOF.
// All modes prefill buffers before timing.
// `--fast` omits generation and verification in the timed region.
#include <errno.h>
#include <fcntl.h>
#include <inttypes.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>
#ifdef KLET_BENCH
#include "klet_vsock.h"
#else
#include <linux/vm_sockets.h>
#endif

#include "vsock-bench-matrix.h"

static unsigned char pattern_byte(uint64_t offset)
{
	enum { PATTERN_PERIOD = 251 };
	return offset % PATTERN_PERIOD;
}

static void fail(const char *operation)
{
	fprintf(stderr, "FAIL vsock-bench %s: %s\n", operation,
		strerror(errno));
	exit(1);
}
static uint64_t number(const char *s)
{
	char *end;
	unsigned long long n;

	errno = 0;
	n = strtoull(s, &end, 10);
	if (errno || !*s || *end || *s == '-') {
		fprintf(stderr, "FAIL vsock-bench invalid number: %s\n", s);
		exit(2);
	}
	return n;
}
static double now(void)
{
	struct timespec t;

	if (clock_gettime(CLOCK_MONOTONIC, &t))
		fail("clock_gettime");
	return (double)t.tv_sec + t.tv_nsec / 1e9;
}
static void send_all(int fd, const unsigned char *buf, size_t len)
{
	while (len) {
		ssize_t n = write(fd, buf, len);

		if (n < 0 && errno == EINTR)
			continue;
		if (n <= 0)
			fail("write");
		buf += n;
		len -= n;
	}
}
// Drain echoes while sending, even when a message exceeds both socket buffers.
static void exchange(int fd, const unsigned char *buf, unsigned char *reply,
		     size_t len)
{
	// Preserve the latency case's blocking syscall path: 64 bytes fit in
	// both transports' default buffers, independently of the peer's reads.
	enum { BLOCKING_EXCHANGE_BYTES = 64 };
	if (len <= BLOCKING_EXCHANGE_BYTES) {
		send_all(fd, buf, len);
		for (size_t got = 0; got < len;) {
			ssize_t n = read(fd, reply + got, len - got);
			if (n < 0 && errno == EINTR)
				continue;
			if (n <= 0) {
				if (!n)
					errno = ECONNRESET;
				fail("echo read");
			}
			got += n;
		}
		return;
	}
	int flags = fcntl(fd, F_GETFL);
	size_t sent = 0, got = 0;

	if (flags < 0 || fcntl(fd, F_SETFL, flags | O_NONBLOCK))
		fail("nonblocking exchange");
	while (sent < len || got < len) {
		struct pollfd p = { .fd = fd,
				    .events = (got < len ? POLLIN : 0) |
					      (sent < len ? POLLOUT : 0) };
		int ready;

		do {
			ready = poll(&p, 1, -1);
		} while (ready < 0 && errno == EINTR);
		if (ready < 0)
			fail("poll exchange");
		if (p.revents & (POLLIN | POLLHUP | POLLERR | POLLNVAL)) {
			ssize_t n = read(fd, reply + got, len - got);
			if (n > 0)
				got += n;
			else if (!n || (errno != EAGAIN && errno != EINTR)) {
				if (!n)
					errno = ECONNRESET;
				fail("echo read");
			}
		}
		if (sent < len && (p.revents & POLLOUT)) {
			ssize_t n = write(fd, buf + sent, len - sent);
			if (n > 0)
				sent += n;
			else if (!n || (errno != EAGAIN && errno != EINTR))
				fail("echo write");
		}
	}
	if (fcntl(fd, F_SETFL, flags))
		fail("restore blocking exchange");
}
static ssize_t receive(int fd, unsigned char *buf, size_t len)
{
	ssize_t n;

	do {
		n = read(fd, buf, len);
	} while (n < 0 && errno == EINTR);
	if (n < 0)
		fail("read");
	return n;
}
static void half_close(int fd)
{
#ifdef KLET_BENCH
	if (klet_vsock_shutdown(fd, SHUT_WR))
#else
	if (shutdown(fd, SHUT_WR))
#endif
		fail("shutdown");
}
static int endpoint(int server, uint32_t cid, uint32_t port)
{
	int fd, accepted;
#ifdef KLET_BENCH
	fd = klet_vsock_open(O_CLOEXEC);
	if (fd < 0)
		fail("open /dev/klet-vsock");
	if (!server) {
		if (klet_vsock_connect(fd, cid, port))
			fail("connect");
		return fd;
	}
	if (klet_vsock_bind(fd, port) || klet_vsock_listen(fd, 16))
		fail("bind/listen");
	fprintf(stderr, "READY vsock-bench cid=2 port=%u\n", port);
	accepted = klet_vsock_accept(fd, O_CLOEXEC, NULL);
#else
	struct sockaddr_vm a = { .svm_family = AF_VSOCK,
				 .svm_cid = server ? VMADDR_CID_ANY : cid,
				 .svm_port = port };
	fd = socket(AF_VSOCK, SOCK_STREAM | SOCK_CLOEXEC, 0);
	if (fd < 0)
		fail("socket AF_VSOCK");
	if (!server) {
		if (connect(fd, (struct sockaddr *)&a, sizeof(a)))
			fail("connect");
		return fd;
	}
	if (bind(fd, (struct sockaddr *)&a, sizeof(a)) || listen(fd, 16))
		fail("bind/listen");
	fprintf(stderr, "READY vsock-bench port=%u\n", port);
	accepted = accept(fd, NULL, NULL);
#endif
	if (accepted < 0)
		fail("accept");
	close(fd);
	return accepted;
}
struct transfer_result {
	uint64_t total, roundtrips;
};
static struct transfer_result run_sender(int fd, unsigned char *buf,
					 unsigned char *reply, size_t size,
					 uint64_t limit, double seconds,
					 double start, int fast, int roundtrip)
{
	uint64_t total = 0, roundtrips = 0;

	while (total < limit && (!seconds || now() - start < seconds)) {
		size_t n = limit - total < size ? limit - total : size;

		for (size_t j = 0; !fast && j < n; j++)
			buf[j] = pattern_byte(total + j);
		if (roundtrip) {
			exchange(fd, buf, reply, n);
			if (!fast && memcmp(buf, reply, n)) {
				errno = EILSEQ;
				fail("echo contents");
			}
			roundtrips++;
		} else {
			send_all(fd, buf, n);
		}
		total += n;
	}
	half_close(fd);
	if (receive(fd, reply, size)) {
		errno = EPROTO;
		fail("unexpected response after shutdown");
	}
	return (struct transfer_result){ total, roundtrips };
}
static uint64_t run_receiver(int fd, unsigned char *buf, size_t size, int fast,
			     int echo)
{
	uint64_t total = 0;

	for (;;) {
		ssize_t n = receive(fd, buf, size);

		if (!n)
			break;
		if (echo) {
			send_all(fd, buf, n);
		} else {
			for (ssize_t j = 0; !fast && j < n; j++) {
				if (buf[j] != pattern_byte(total + j)) {
					fprintf(stderr,
						"FAIL vsock-bench offset=%" PRIu64
						" expected=%u got=%u\n",
						total + j,
						(unsigned int)pattern_byte(
							total + j),
						buf[j]);
					exit(1);
				}
			}
		}
		total += n;
	}
	half_close(fd);
	return total;
}
int main(int argc, char **argv)
{
	const char *usage =
		"Usage: PROGRAM {sink|source|echo|roundtrip} "
		"{listen PORT|connect CID PORT} [--bytes N|--seconds N] "
		"[--size N] [--fast]\nDefault: 256 MiB, message size 65536. "
		"Sink/echo end at peer EOF. --matrix prints the shared benchmark cases.\n";
	int server, fd, index, source, echo, roundtrip, fast = 0;
	uint64_t roundtrips = 0;
	uint64_t cid = 0, port, limit = 256ULL * 1024 * 1024, total = 0;
	size_t size = 65536;
	double seconds = 0, start, elapsed;
	unsigned char *buf, *reply;

	if (argc == 2 && !strcmp(argv[1], "--matrix")) {
		for (size_t i = 0; i < VSOCK_CASE_COUNT; i++) {
			const struct vsock_case *c = &vsock_cases[i];
			printf("%s %s %s %s %s\n", c->guest, c->host, c->size,
			       c->bytes, c->port);
		}
		return 0;
	}
	if (argc == 2 && !strcmp(argv[1], "--help")) {
		fputs(usage, stdout);
		return 0;
	}
	if (argc < 4) {
		fputs(usage, stderr);
		return 2;
	}
	source = !strcmp(argv[1], "source");
	echo = !strcmp(argv[1], "echo");
	roundtrip = !strcmp(argv[1], "roundtrip");
	if (!source && !echo && !roundtrip && strcmp(argv[1], "sink"))
		return 2;
	server = !strcmp(argv[2], "listen");
	index = 3;
	if (!server) {
		if (strcmp(argv[2], "connect") || argc < 5)
			return 2;
		cid = number(argv[index++]);
	}
	port = number(argv[index++]);
	if (cid >= UINT32_MAX || !port || port >= UINT32_MAX)
		return 2;
	while (index < argc) {
		if (!strcmp(argv[index], "--fast")) {
			fast = 1;
			index++;
			continue;
		}
		if (index + 1 == argc)
			return 2;
		uint64_t n = number(argv[index + 1]);

		if (!strcmp(argv[index], "--bytes")) {
			limit = n;
			seconds = 0;
		} else if (!strcmp(argv[index], "--seconds")) {
			seconds = n;
			limit = UINT64_MAX;
		} else if (!strcmp(argv[index], "--size")) {
			if (!n || n > 16 * 1024 * 1024)
				return 2;
			size = n;
		} else {
			return 2;
		}
		index += 2;
	}
	signal(SIGPIPE, SIG_IGN);
	buf = malloc(size);
	reply = malloc(size);
	if (!buf || !reply)
		fail("malloc");
	// Fault in and initialize buffers before the timed region.
	memset(buf, 0xa5, size);
	memset(reply, 0, size);
	fd = endpoint(server, cid, port);
	start = now();
	if (source || roundtrip) {
		struct transfer_result result =
			run_sender(fd, buf, reply, size, limit, seconds, start,
				   fast, roundtrip);
		total = result.total;
		roundtrips = result.roundtrips;
	} else {
		total = run_receiver(fd, buf, size, fast, echo);
	}
	elapsed = now() - start;
	close(fd);
	fprintf(stderr,
		"PASS vsock-bench mode=%s bytes=%" PRIu64
		" seconds=%.6f MiB/s=%.3f size=%zu fast=%d roundtrips/s=%.3f\n",
		argv[1], total, elapsed, total / 1048576.0 / elapsed, size,
		fast, roundtrips / elapsed);
	free(buf);
	free(reply);
	return 0;
}
