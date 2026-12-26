// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/vm_sockets.h>
#include <poll.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/reboot.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <unistd.h>
#ifdef TEST_HOST
#include "klet_vsock.h"
#include "../../tools/asterinas/launch-asterinas.h"
#define SIDE "host"
static int kill_ready[2];
#else
#define SIDE "guest"
#endif

static const size_t sizes[] = {
	1, 4096, 16384, 65536, 262144, 1048576, 4194304
};
static unsigned char buffer[65536];
#include <typedio_abi_generated.h>
#define GUEST_CID TIO_VSOCK_FIRST_GUEST_CID
enum request_mode {
	MODE_ECHO,
	MODE_CLOSE_IN_FLIGHT,
	MODE_CLOSE,
	MODE_HOLD_FOR_KILL
};
struct request {
	uint64_t len;
	uint32_t mode;
	uint32_t reserved;
};

static void finish(int status)
{
#ifndef TEST_HOST
	if (getpid() == 1) {
		printf("KLET-WORKLOAD-EXIT %d\n", status);
		fflush(NULL);
		reboot(RB_POWER_OFF);
	}
#endif
	exit(status);
}
static void check(int condition, const char *what)
{
	if (!condition) {
		fprintf(stderr,
			"TYPEDIO-VSOCK: FAIL %s pid=%d %s errno=%d (%s)\n",
			SIDE, getpid(), what, errno, strerror(errno));
		finish(1);
	}
}
static void ready(int fd, short events)
{
	struct pollfd p = { .fd = fd, .events = events };
	int n;
	do {
		n = poll(&p, 1, 30000);
	} while (n < 0 && errno == EINTR);
	check(n == 1 && (p.revents & (events | POLLERR | POLLHUP)),
	      "poll readiness/timeout");
}
static int open_socket(int nonblock)
{
#ifdef TEST_HOST
	return klet_vsock_open(O_CLOEXEC | (nonblock ? O_NONBLOCK : 0));
#else
	return socket(
		AF_VSOCK,
		SOCK_STREAM | SOCK_CLOEXEC | (nonblock ? SOCK_NONBLOCK : 0), 0);
#endif
}
static int connect_socket(int fd, uint32_t cid, uint32_t port)
{
#ifdef TEST_HOST
	return klet_vsock_connect(fd, cid, port);
#else
	struct sockaddr_vm address = { .svm_family = AF_VSOCK,
				       .svm_cid = cid,
				       .svm_port = port };
	return connect(fd, (struct sockaddr *)&address, sizeof(address));
#endif
}
static int listener(uint32_t port)
{
	int fd = open_socket(0);
	check(fd >= 0, "open listener");
#ifdef TEST_HOST
	check(!klet_vsock_bind(fd, port) && !klet_vsock_listen(fd, 64),
	      "bind/listen");
#else
	struct sockaddr_vm address = { .svm_family = AF_VSOCK,
				       .svm_cid = VMADDR_CID_ANY,
				       .svm_port = port };
	check(!bind(fd, (struct sockaddr *)&address, sizeof(address)) &&
		      !listen(fd, 64),
	      "bind ANY/listen");
#endif
	return fd;
}
static int accept_socket(int fd)
{
#ifdef TEST_HOST
	return klet_vsock_accept(fd, O_CLOEXEC, NULL);
#else
	return accept4(fd, NULL, NULL, SOCK_CLOEXEC);
#endif
}
static void shut(int fd)
{
#ifdef TEST_HOST
	check(!klet_vsock_shutdown(fd, SHUT_WR), "half close");
#else
	check(!shutdown(fd, SHUT_WR), "half close");
#endif
}
static int client(uint32_t cid, uint32_t port, int nonblock)
{
	int fd = open_socket(nonblock);
	check(fd >= 0, "open client");
	int rc = connect_socket(fd, cid, port);
#ifndef TEST_HOST
	if (rc < 0 && errno == EINPROGRESS) {
		ready(fd, POLLOUT);
		int error = -1;
		socklen_t len = sizeof(error);
		check(!getsockopt(fd, SOL_SOCKET, SO_ERROR, &error, &len) &&
			      error == 0,
		      "nonblocking connect SO_ERROR");
		rc = 0;
	}
	struct sockaddr_vm name;
	socklen_t len = sizeof(name);
	check(!getsockname(fd, (struct sockaddr *)&name, &len) &&
		      name.svm_cid == GUEST_CID &&
		      name.svm_port != VMADDR_PORT_ANY,
	      "getsockname auto port");
	len = sizeof(name);
	check(!getpeername(fd, (struct sockaddr *)&name, &len) &&
		      name.svm_cid == cid && name.svm_port == port,
	      "getpeername");
#endif
	check(rc == 0, "connect");
	return fd;
}
static void write_all(int fd, const void *data, size_t len)
{
	const unsigned char *p = data;
	while (len) {
		ssize_t n = write(fd, p, len);
		if (n < 0 && (errno == EAGAIN || errno == EINTR)) {
			ready(fd, POLLOUT);
			continue;
		}
		check(n > 0, "write progress");
		p += n;
		len -= n;
	}
}
static ssize_t read_some(int fd, void *data, size_t len)
{
	for (;;) {
		ssize_t n = read(fd, data, len);
		if (n < 0 && (errno == EAGAIN || errno == EINTR)) {
			ready(fd, POLLIN);
			continue;
		}
		check(n >= 0, "read");
		return n;
	}
}
static void read_all(int fd, void *data, size_t len)
{
	unsigned char *p = data;
	while (len) {
		ssize_t n = read_some(fd, p, len);
		check(n > 0, "premature EOF");
		p += n;
		len -= n;
	}
}
static void send_pattern(int fd, uint64_t len)
{
	for (uint64_t offset = 0; offset < len;) {
		size_t n = len - offset < sizeof(buffer) ? len - offset :
							   sizeof(buffer);
		for (size_t i = 0; i < n; i++)
			buffer[i] = (offset + i) % 251;
		write_all(fd, buffer, n);
		offset += n;
	}
}
static void receive_pattern(int fd, uint64_t len)
{
	for (uint64_t offset = 0; offset < len;) {
		size_t n = len - offset < sizeof(buffer) ? len - offset :
							   sizeof(buffer);
		read_all(fd, buffer, n);
		for (size_t i = 0; i < n; i++) {
			if (buffer[i] != (offset + i) % 251) {
				fprintf(stderr,
					"TYPEDIO-VSOCK: mismatch %s offset=%llu expected=%u actual=%u\n",
					SIDE, (unsigned long long)(offset + i),
					(unsigned)((offset + i) % 251),
					buffer[i]);
				check(0, "data integrity");
			}
		}
		offset += n;
	}
}
static void serve_one(int fd)
{
	struct request req;
	read_all(fd, &req, sizeof(req));
	check(req.len <= 8 * 1024 * 1024 && req.reserved == 0,
	      "request bounds");
	if (req.mode == MODE_CLOSE) {
		close(fd);
		return;
	}
	if (req.mode == MODE_HOLD_FOR_KILL) {
#ifdef TEST_HOST
		check(write(kill_ready[1], "K", 1) == 1,
		      "signal open-flow kill readiness");
#endif
		ssize_t n = read(fd, buffer, 1);
		check(n == 0 || (n < 0 && errno == ECONNRESET),
		      "kernelet teardown wakes open peer");
		puts("TYPEDIO-VSOCK: PASS host open connection teardown");
		close(fd);
		return;
	}
	receive_pattern(fd, req.len);
	check(read_some(fd, buffer, 1) == 0, "half-close EOF");
	send_pattern(fd, req.len);
	if (req.mode != MODE_CLOSE_IN_FLIGHT)
		shut(fd);
	close(fd);
}
static void reap(pid_t pid)
{
	int status;
	check(waitpid(pid, &status, 0) == pid && WIFEXITED(status) &&
		      !WEXITSTATUS(status),
	      "child exit status");
}
static void server(int listen_fd, int count)
{
	pid_t children[64];
	check(count <= 64, "server count");
	for (int i = 0; i < count; i++) {
		int fd = accept_socket(listen_fd);
		check(fd >= 0, "accept");
		children[i] = fork();
		check(children[i] >= 0, "fork server worker");
		if (!children[i]) {
			close(listen_fd);
			serve_one(fd);
			exit(0);
		}
		close(fd);
	}
	close(listen_fd);
	for (int i = 0; i < count; i++)
		reap(children[i]);
}
// Exercise each direction without an EAGAIN call or a fresh epoll registration.
// Local peers let the test order publication after the short operation exactly.
static void edge_event(int ep, uint32_t events)
{
	struct epoll_event event;
	check(epoll_wait(ep, &event, 1, 5000) == 1 && (event.events & events),
	      "edge-triggered event timeout");
}
static void edge_io(int fd, int peer)
{
	struct epoll_event event = { .events = EPOLLIN | EPOLLET,
				     .data.fd = fd };
	char small[8];
	int ep = epoll_create1(EPOLL_CLOEXEC);
	check(ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, fd, &event),
	      "edge read registration");
	check(write(peer, "a", 1) == 1, "edge first publication");
	edge_event(ep, EPOLLIN);
#ifndef TEST_HOST
	check(recv(fd, small, sizeof(small), MSG_PEEK) == 1 && small[0] == 'a',
	      "edge short peek");
	check(epoll_wait(ep, &event, 1, 20) == 0,
	      "edge peek must not re-notify queued data");
#endif
	check(read(fd, small, sizeof(small)) == 1 && small[0] == 'a',
	      "edge short read without EAGAIN");
	check(epoll_wait(ep, &event, 1, 0) == 0,
	      "edge consumed readable event");
	check(write(peer, "b", 1) == 1, "edge later publication");
	edge_event(ep, EPOLLIN);
	check(read(fd, small, 1) == 1 && small[0] == 'b', "edge later read");
	close(ep);

	ep = epoll_create1(EPOLL_CLOEXEC);
	event = (struct epoll_event){ .events = EPOLLOUT | EPOLLET,
				      .data.fd = fd };
	check(ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, fd, &event),
	      "edge write registration");
	edge_event(ep, EPOLLOUT);
	size_t len = 8 * 1024 * 1024;
	char *large = calloc(1, len);
	check(large != NULL, "edge write buffer");
	ssize_t n = write(fd, large, len);
	check(n > 0 && (size_t)n < len, "edge short write without EAGAIN");
	check(epoll_wait(ep, &event, 1, 0) == 0,
	      "edge consumed writable event");
	check(read(peer, small, 1) == 1, "edge peer frees one byte");
	edge_event(ep, EPOLLOUT);
	read_all(peer, large, n - 1);
	free(large);
	close(ep);
#ifndef TEST_HOST
	// Race receive-side shutdown against a blocking empty receive's demand.
	// A shared file description makes shutdown visible to the blocked reader.
	int gate[2];
	check(!pipe(gate) && !fcntl(fd, F_SETFL, 0), "shutdown race setup");
	pid_t child = fork();
	check(child >= 0, "shutdown race fork");
	if (!child) {
		close(gate[1]);
		read_all(gate[0], small, 1);
		check(!shutdown(fd, SHUT_RD), "racing read shutdown");
		close(gate[0]);
		exit(0);
	}
	close(gate[0]);
	check(write(gate[1], "x", 1) == 1, "shutdown race release");
	close(gate[1]);
	check(read(fd, small, 1) == 0, "read shutdown wakes receive with EOF");
	reap(child);
#endif
}
static void edge_polling(void)
{
#ifdef TEST_HOST
	uint32_t cid = VMADDR_CID_HOST;
#else
	uint32_t cid = GUEST_CID;
#endif
	int l = listener(8100);
	int ep = epoll_create1(EPOLL_CLOEXEC);
	struct epoll_event event = { .events = EPOLLIN | EPOLLET,
				     .data.fd = l };
	check(ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, l, &event),
	      "edge listener registration");
	// Accept exactly one connection per event, never probing an empty backlog.
	for (int i = 0; i < 2; i++) {
		int fd = client(cid, 8100, 0);
		edge_event(ep, EPOLLIN);
		int peer = accept_socket(l);
		check(peer >= 0, "edge accept");
		check(!fcntl(fd, F_SETFL, O_NONBLOCK) &&
			      !fcntl(peer, F_SETFL, O_NONBLOCK),
		      "edge nonblocking peers");
		// Use a fresh TX ring for each direction, so the short write fills
		// the pipe instead of stopping at a wrap with space still available.
		edge_io(i == 0 ? fd : peer, i == 0 ? peer : fd);
		close(peer);
		close(fd);
		check(epoll_wait(ep, &event, 1, 0) == 0,
		      "edge listener drained");
	}
	close(ep);
	close(l);
#ifndef TEST_HOST
	puts("TYPEDIO-VSOCK: PASS guest short edge peek and read-shutdown race");
#endif
	printf("TYPEDIO-VSOCK: PASS %s edge-triggered short read/write/accept\n",
	       SIDE);
}
#ifndef TEST_HOST
static void check_empty_receive(int fd, size_t size)
{
	errno = 0;
	check(recv(fd, buffer, 1, MSG_DONTWAIT) == -1 && errno == EAGAIN,
	      "MSG_DONTWAIT empty receive");
	if (size == 1) {
		struct timeval timeout = { .tv_usec = 20000 };
		check(!setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout,
				  sizeof(timeout)),
		      "set receive timeout");
		check(read(fd, buffer, 1) == -1 && errno == EAGAIN,
		      "blocking receive timeout");
		memset(&timeout, 0, sizeof(timeout));
		check(!setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &timeout,
				  sizeof(timeout)),
		      "clear receive timeout");
		puts("TYPEDIO-VSOCK: PASS guest receive timeout");
	}
}
static void check_peek_receive(int fd, size_t size)
{
	int ep = epoll_create1(EPOLL_CLOEXEC);
	struct epoll_event event = { .events = EPOLLIN | EPOLLRDHUP,
				     .data.fd = fd };
	check(ep >= 0 && !epoll_ctl(ep, EPOLL_CTL_ADD, fd, &event),
	      "epoll registration");
	check(epoll_wait(ep, &event, 1, 30000) == 1, "epoll receive wakeup");
	close(ep);
	ready(fd, POLLIN);
	check(recv(fd, buffer, 1, MSG_PEEK) == 1 && buffer[0] == 0,
	      "MSG_PEEK retains first byte");
	struct iovec peek_iov[2] = { { buffer, 1 },
				     { buffer + 1, size > 1 ? 1 : 0 } };
	struct msghdr peek_msg = { .msg_iov = peek_iov, .msg_iovlen = 2 };
	ssize_t peeked = recvmsg(fd, &peek_msg, MSG_PEEK);
	check(peeked >= 1 && buffer[0] == 0 && (peeked == 1 || buffer[1] == 1),
	      "recvmsg vectored peek");
}
static void check_terminal(int fd)
{
	struct pollfd terminal = { .fd = fd,
				   .events = POLLIN | POLLRDHUP | POLLOUT };
	check(poll(&terminal, 1, 0) == 1 && (terminal.revents & POLLRDHUP) &&
		      (terminal.revents & POLLHUP),
	      "poll half-close/full-close flags");
}
#endif
static void roundtrip(size_t size, int nonblock, unsigned mode)
{
#ifdef TEST_HOST
	int fd = client(GUEST_CID, 8001, 0);
	(void)nonblock;
#else
	int fd = client(VMADDR_CID_HOST, 8000, nonblock);
	check_empty_receive(fd, size);
#endif
	struct request req = { .len = size, .mode = mode };
#ifndef TEST_HOST
	struct iovec iov[2] = { { &req, 8 },
				{ (char *)&req + 8, sizeof(req) - 8 } };
	struct msghdr msg = { .msg_iov = iov, .msg_iovlen = 2 };
	check(sendmsg(fd, &msg, MSG_NOSIGNAL) == sizeof(req),
	      "sendmsg vectored header");
#else
	write_all(fd, &req, sizeof(req));
#endif
	send_pattern(fd, size);
	shut(fd);
#ifndef TEST_HOST
	check_peek_receive(fd, size);
#endif
	receive_pattern(fd, size);
	check(read_some(fd, buffer, 1) == 0, "response EOF after drain");
#ifndef TEST_HOST
	check_terminal(fd);
#endif

	close(fd);
	printf("TYPEDIO-VSOCK: PASS %s integrity bytes=%zu nonblock=%d close-in-flight=%u\n",
	       SIDE, size, nonblock, mode);
}
#ifndef TEST_HOST
static void faults(void)
{
	int fd = client(VMADDR_CID_HOST, 8000, 0);
	struct request req = { .len = 4096 };
	write_all(fd, &req, sizeof(req));
	unsigned char *p = mmap(NULL, 8192, PROT_READ | PROT_WRITE,
				MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	check(p != MAP_FAILED, "fault buffer mmap");
	for (int i = 0; i < 4096; i++)
		p[i] = i % 251;
	check(!mprotect(p + 4096, 4096, PROT_NONE), "fault buffer protect");
	check(write(fd, p, 8192) == 4096, "partial send on user fault");
	shut(fd);
	receive_pattern(fd, 4096);
	check(read_some(fd, buffer, 1) == 0, "fault transfer EOF");
	close(fd);
	munmap(p, 8192);
	puts("TYPEDIO-VSOCK: PASS guest partial send fault");
	fd = client(VMADDR_CID_HOST, 8000, 0);
	req.len = 8192;
	struct iovec hdr[2] = { { &req, 8 }, { (char *)&req + 8, 8 } };
	check(writev(fd, hdr, 2) == sizeof(req), "writev header");
	send_pattern(fd, 8192);
	shut(fd);
	ready(fd, POLLIN);
	p = mmap(NULL, 8192, PROT_READ | PROT_WRITE,
		 MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	check(p != MAP_FAILED && !mprotect(p + 4096, 4096, PROT_NONE),
	      "receive fault buffer");
	check(read(fd, p, 8192) == 4096, "partial receive fault");
	for (int i = 0; i < 4096; i++)
		check(p[i] == i % 251, "receive fault prefix contents");
	check(!mprotect(p + 4096, 4096, PROT_READ | PROT_WRITE),
	      "unprotect receive tail");
	struct iovec tail[2] = { { p + 4096, 2048 }, { p + 6144, 2048 } };
	check(readv(fd, tail, 2) == 4096, "readv remaining bytes");
	for (int i = 4096; i < 8192; i++)
		check(p[i] == i % 251, "readv contents");
	check(read_some(fd, buffer, 1) == 0, "receive fault EOF");
	check(!shutdown(fd, SHUT_RD) && read(fd, buffer, 1) == 0,
	      "shutdown read EOF");
	close(fd);
	munmap(p, 8192);
	puts("TYPEDIO-VSOCK: PASS guest partial user fault");
}
#endif
int main(int argc, char **argv)
{
	if (argc == 2 && !strcmp(argv[1], "--help")) {
		puts("Usage: typedio-vsock-test (paired guest/host fixture; ports 8000/8001, CID 3)");
		return 0;
	}
	setvbuf(stdout, NULL, _IONBF, 0);
	signal(SIGPIPE, SIG_IGN);
	alarm(240);
	edge_polling();
#ifdef TEST_HOST
	check(!pipe2(kill_ready, O_CLOEXEC), "kill synchronization pipe");
	int l = listener(8000);
	pid_t service = fork();
	check(service >= 0, "fork host listener");
	if (!service) {
		server(l, 27);
		return 0;
	}
	close(l);
	pid_t guest = fork();
	check(guest >= 0, "fork launcher");
	if (!guest) {
		execl("/vsock-launch", "vsock-launch", "--kill-on-sigusr1",
		      NULL);
		check(0, "exec launcher");
	}
	// A separate readiness probe is accepted and closed by the guest before its
	// seven host-client cases. Failed probes never occupy a guest accept slot.
	int probe = -1;
	for (int i = 0; i < 600; i++) {
		probe = open_socket(0);
		check(probe >= 0, "probe open");
		if (!connect_socket(probe, GUEST_CID, 8001))
			break;
		close(probe);
		probe = -1;
		usleep(100000);
	}
	check(probe >= 0, "guest listener ready");
	struct request probe_req = { .mode = MODE_CLOSE };
	write_all(probe, &probe_req, sizeof(probe_req));
	close(probe);
	for (size_t i = 0; i < sizeof(sizes) / sizeof(sizes[0]); i++)
		roundtrip(sizes[i], 0,
			  i == 6 ? MODE_CLOSE_IN_FLIGHT : MODE_ECHO);
	char marker;
	read_all(kill_ready[0], &marker, 1);
	check(marker == 'K' && !kill(guest, SIGUSR1),
	      "kill kernelet with open flow");
	int status;
	check(waitpid(guest, &status, 0) == guest && WIFEXITED(status) &&
		      WEXITSTATUS(status) == ASTER_EXIT_REQUESTED_KILL,
	      "requested launcher termination");
	puts("TYPEDIO-VSOCK: PASS launcher KLET_KILL with open connection");
	reap(service);
	close(kill_ready[0]);
	close(kill_ready[1]);
	puts("TYPEDIO-VSOCK: PASS host ALL and peers closed");
#else
	int automatic = open_socket(0);
	struct sockaddr_vm automatic_name = { .svm_family = AF_VSOCK,
					      .svm_cid = VMADDR_CID_ANY,
					      .svm_port = 0 };
	check(automatic >= 0 &&
		      !bind(automatic, (struct sockaddr *)&automatic_name,
			    sizeof(automatic_name)),
	      "bind automatic port");
	socklen_t automatic_len = sizeof(automatic_name);
	check(!getsockname(automatic, (struct sockaddr *)&automatic_name,
			   &automatic_len) &&
		      automatic_name.svm_cid == GUEST_CID &&
		      automatic_name.svm_port >= 49152 &&
		      automatic_name.svm_port != VMADDR_PORT_ANY,
	      "automatic bound name");
	close(automatic);
	puts("TYPEDIO-VSOCK: PASS guest bind ANY/automatic port");
	int l = listener(8001);
	pid_t service = fork();
	check(service >= 0, "fork guest listener");
	if (!service) {
		server(l, 8);
		return 0;
	}
	close(l);
	int refused = open_socket(0);
	check(refused >= 0, "refused open");
	check(connect_socket(refused, VMADDR_CID_HOST, 8999) == -1 &&
		      errno == ECONNREFUSED,
	      "connection refused");
	close(refused);
	refused = open_socket(1);
	check(refused >= 0, "nonblocking refused open");
	check(connect_socket(refused, VMADDR_CID_HOST, 8999) == -1 &&
		      errno == EINPROGRESS,
	      "nonblocking refused starts asynchronously");
	ready(refused, POLLOUT);
	int error = 0;
	socklen_t error_len = sizeof(error);
	check(!getsockopt(refused, SOL_SOCKET, SO_ERROR, &error, &error_len) &&
		      error == ECONNREFUSED,
	      "asynchronous refused SO_ERROR");
	check(!getsockopt(refused, SOL_SOCKET, SO_ERROR, &error, &error_len) &&
		      error == 0,
	      "SO_ERROR clears");
	close(refused);
	puts("TYPEDIO-VSOCK: PASS guest connection refused");
	for (size_t i = 0; i < sizeof(sizes) / sizeof(sizes[0]); i++)
		roundtrip(sizes[i], i % 2,
			  i == 6 ? MODE_CLOSE_IN_FLIGHT : MODE_ECHO);
	pid_t children[16];
	for (int i = 0; i < 16; i++) {
		children[i] = fork();
		check(children[i] >= 0, "fork concurrent client");
		if (!children[i]) {
			roundtrip(262144 + i, 1, MODE_ECHO);
			return 0;
		}
	}
	for (int i = 0; i < 16; i++)
		reap(children[i]);
	puts("TYPEDIO-VSOCK: PASS guest 16 concurrent connections");
	faults();
	int gone = client(VMADDR_CID_HOST, 8000, 0);
	struct request req = { .mode = MODE_CLOSE };
	write_all(gone, &req, sizeof(req));
	check(read_some(gone, buffer, 1) == 0, "host process disappears EOF");
	check(write(gone, buffer, 1) == -1 && errno == EPIPE,
	      "host process disappears EPIPE");
	close(gone);
	puts("TYPEDIO-VSOCK: PASS guest host peer disappearance");
	reap(service);
	int held = client(VMADDR_CID_HOST, 8000, 0);
	req.mode = MODE_HOLD_FOR_KILL;
	// Log before the data-path rendezvous lets the host kill the sandbox.
	puts("TYPEDIO-VSOCK: PASS guest ALL (ready for KLET_KILL with connection open)");
	puts("KLET-WORKLOAD-EXIT 0");
	fflush(NULL);
	write_all(held, &req, sizeof(req));
	for (;;)
		pause();

#endif
	return 0;
}
