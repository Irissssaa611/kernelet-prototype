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
#include <sys/epoll.h>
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
static void edge_check(int condition, const char *what)
{
	if (!condition)
		fprintf(stderr, "FAIL klet-vsock %s\n", what);
	CHECK(condition);
}
// Exercise each direction without an EAGAIN call or a fresh epoll registration.
// Local peers let the test order publication after the short operation exactly.
static void edge_event(int ep, uint32_t events)
{
	struct epoll_event event;
	edge_check(epoll_wait(ep, &event, 1, 5000) == 1 &&
			   (event.events & events),
		   "edge-triggered event timeout");
}
static void edge_io(int fd, int peer)
{
	struct epoll_event event = { .events = EPOLLIN | EPOLLET,
				     .data.fd = fd };
	char small[8];
	int ep = epoll_create1(EPOLL_CLOEXEC);
	edge_check(ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, fd, &event),
		   "edge read registration");
	edge_check(write(peer, "a", 1) == 1, "edge first publication");
	edge_event(ep, EPOLLIN);
	edge_check(read(fd, small, sizeof(small)) == 1 && small[0] == 'a',
		   "edge short read without EAGAIN");
	edge_check(epoll_wait(ep, &event, 1, 0) == 0,
		   "edge consumed readable event");
	edge_check(write(peer, "b", 1) == 1, "edge later publication");
	edge_event(ep, EPOLLIN);
	edge_check(read(fd, small, 1) == 1 && small[0] == 'b',
		   "edge later read");
	close(ep);

	ep = epoll_create1(EPOLL_CLOEXEC);
	event = (struct epoll_event){ .events = EPOLLOUT | EPOLLET,
				      .data.fd = fd };
	edge_check(ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, fd, &event),
		   "edge write registration");
	edge_event(ep, EPOLLOUT);
	size_t len = 8 * 1024 * 1024;
	char *large = calloc(1, len);
	edge_check(large != NULL, "edge write buffer");
	ssize_t n = write(fd, large, len);
	edge_check(n > 0 && (size_t)n < len, "edge short write without EAGAIN");
	edge_check(epoll_wait(ep, &event, 1, 0) == 0,
		   "edge consumed writable event");
	edge_check(read(peer, small, 1) == 1, "edge peer frees one byte");
	edge_event(ep, EPOLLOUT);
	for (size_t left = n - 1; left;) {
		ssize_t got = read(peer, large, left);
		CHECK(got > 0 && (size_t)got <= left);
		left -= got;
	}
	free(large);
	close(ep);
}
static void edge_polling(void)
{
	struct klet_vsock_addr address;
	int l = klet_vsock_open(O_CLOEXEC);
	CHECK(l >= 0 && !klet_vsock_bind(l, 0) && !klet_vsock_listen(l, 2));
	CHECK(!klet_vsock_name(l, 0, &address));
	int ep = epoll_create1(EPOLL_CLOEXEC);
	struct epoll_event event = { .events = EPOLLIN | EPOLLET,
				     .data.fd = l };
	edge_check(ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, l, &event),
		   "edge listener registration");
	// Accept exactly one connection per event, never probing an empty backlog.
	for (int i = 0; i < 2; i++) {
		int fd = klet_vsock_open(O_CLOEXEC);
		CHECK(fd >= 0 && !klet_vsock_connect(fd, 2, address.port));
		edge_event(ep, EPOLLIN);
		int peer = klet_vsock_accept(l, O_CLOEXEC, NULL);
		edge_check(peer >= 0, "edge accept");
		edge_check(!fcntl(fd, F_SETFL, O_NONBLOCK) &&
				   !fcntl(peer, F_SETFL, O_NONBLOCK),
			   "edge nonblocking peers");
		// Use a fresh TX ring for each direction, so the short write fills
		// the pipe instead of stopping at a wrap with space still available.
		edge_io(i == 0 ? fd : peer, i == 0 ? peer : fd);
		close(peer);
		close(fd);
		edge_check(epoll_wait(ep, &event, 1, 0) == 0,
			   "edge listener drained");
	}
	close(ep);
	close(l);
	puts("PASS klet-vsock edge-triggered short read/write/accept");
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
	edge_polling();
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
