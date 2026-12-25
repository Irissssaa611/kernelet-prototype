// SPDX-License-Identifier: MPL-2.0
// Self-checking host-loopback integration tests; no guest frontend is required.
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>
#include "klet_vsock.h"

#define CHECK(condition)                                                            \
	do {                                                                        \
		if (!(condition)) {                                                 \
			fprintf(stderr,                                             \
				"FAIL klet-vsock line=%d check=%s errno=%d (%s)\n", \
				__LINE__, #condition, errno, strerror(errno));      \
			exit(1);                                                    \
		}                                                                   \
	} while (0)
static void timeout(int sig)
{
	(void)sig;
	const char message[] = "FAIL klet-vsock timeout (blocked operation)\n";
	ssize_t ignored = write(STDERR_FILENO, message, sizeof(message) - 1);
	(void)ignored;
	_exit(1);
}
int main(int argc, char **argv)
{
	int listener, client, peer, other, status;
	struct klet_vsock_addr address;
	struct pollfd p;
	char buf[65536], output[65536];
	size_t filled = 0;
	ssize_t n;
	pid_t child;

	if (argc == 2 && !strcmp(argv[1], "--help")) {
		puts("Usage: klet-vsock-test (load endovisor.ko first; 20-second timeout)");
		return 0;
	}
	CHECK(argc == 1);
	signal(SIGALRM, timeout);
	signal(SIGPIPE, SIG_IGN);
	alarm(20);
	listener = klet_vsock_open(O_CLOEXEC | O_NONBLOCK);
	CHECK(listener >= 0);
	CHECK(klet_vsock_bind(listener, 0) == 0);
	CHECK(klet_vsock_name(listener, 0, &address) == 0 && address.cid == 2 &&
	      address.port);
	CHECK(klet_vsock_listen(listener, 1) == 0);
	CHECK(klet_vsock_accept(listener, 0, NULL) == -1 && errno == EAGAIN);
	other = klet_vsock_open(O_CLOEXEC);
	CHECK(other >= 0);
	CHECK(klet_vsock_bind(other, address.port) == -1 &&
	      errno == EADDRINUSE);
	close(other);
	puts("PASS klet-vsock bind/listen/empty-accept/duplicate-port");

	client = klet_vsock_open(O_CLOEXEC | O_NONBLOCK);
	CHECK(client >= 0);
	CHECK(klet_vsock_connect(client, 2, address.port) == 0);
	other = klet_vsock_open(O_CLOEXEC);
	CHECK(other >= 0);
	CHECK(klet_vsock_connect(other, 2, address.port) == -1 &&
	      errno == ECONNREFUSED);
	close(other);
	peer = klet_vsock_accept(listener, O_CLOEXEC | O_NONBLOCK, &address);
	CHECK(peer >= 0 && address.cid == 2);
	CHECK(fcntl(peer, F_GETFD) & FD_CLOEXEC);
	CHECK(fcntl(peer, F_GETFL) & O_NONBLOCK);
	CHECK(klet_vsock_name(client, 1, &address) == 0 && address.cid == 2);
	CHECK(read(peer, output, 1) == -1 && errno == EAGAIN);
	puts("PASS klet-vsock connect/accept/backlog/nonblock/names");

	memset(buf, 0x5a, sizeof(buf));
	while ((n = write(client, buf, sizeof(buf))) > 0) {
		filled += n;
		CHECK(filled <= 16 * 1024 * 1024);
	}
	CHECK(n == -1 && errno == EAGAIN && filled >= 1024 * 1024);
	p = (struct pollfd){ .fd = client, .events = POLLOUT };
	CHECK(poll(&p, 1, 0) == 0);
	for (size_t remaining = filled; remaining;) {
		n = read(peer, output, sizeof(output));
		CHECK(n > 0 && (size_t)n <= remaining &&
		      !memcmp(buf, output, n));
		remaining -= n;
	}
	CHECK(poll(&p, 1, 0) == 1 && (p.revents & POLLOUT));
	puts("PASS klet-vsock capacity/backpressure/contents/poll");

	CHECK(fcntl(peer, F_SETFL, fcntl(peer, F_GETFL) & ~O_NONBLOCK) == 0);
	child = fork();
	CHECK(child >= 0);
	if (!child) {
		CHECK(read(peer, output, 1) == 1 && output[0] == 'X');
		CHECK(write(peer, "Y", 1) == 1);
		_exit(0);
	}
	CHECK(write(client, "X", 1) == 1);
	p = (struct pollfd){ .fd = client, .events = POLLIN };
	CHECK(poll(&p, 1, 5000) == 1 && (p.revents & POLLIN));
	CHECK(read(client, output, 1) == 1 && output[0] == 'Y');
	CHECK(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	      !WEXITSTATUS(status));
	puts("PASS klet-vsock blocking-wake/full-duplex");

	CHECK(write(client, "last", 4) == 4);
	CHECK(klet_vsock_shutdown(client, SHUT_WR) == 0);
	CHECK(write(client, "x", 1) == -1 && errno == EPIPE);
	CHECK(read(peer, output, 4) == 4 && !memcmp(output, "last", 4));
	CHECK(read(peer, output, 1) == 0);
	CHECK(write(peer, "reply", 5) == 5);
	CHECK(read(client, output, 5) == 5 && !memcmp(output, "reply", 5));
	CHECK(klet_vsock_shutdown(client, SHUT_RD) == 0);
	CHECK(write(peer, "x", 1) == -1 && errno == EPIPE);
	close(peer);
	close(client);
	close(listener);
	puts("PASS klet-vsock half-close/drain/EOF/EPIPE/cleanup");

	other = klet_vsock_open(O_CLOEXEC);
	CHECK(other >= 0);
	CHECK(klet_vsock_connect(other, 0xfffffffeU, 8000) == -1 &&
	      errno == EHOSTUNREACH);
	close(other);
	puts("PASS klet-vsock unknown-destination");
	puts("PASS klet-vsock ALL");
	return 0;
}
