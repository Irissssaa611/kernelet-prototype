// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <fcntl.h>
#include <netinet/in.h>
#include <sys/mount.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <sys/wait.h>

#include "test.h"

enum { TIMEOUT_SECONDS = 20 };

static void receive_byte(int fd, char expected)
{
	char byte;

	read_all(fd, &byte, sizeof(byte));
	expect(byte == expected, "expected '%c', received %#x", expected,
	       (unsigned char)byte);
}

static void test_socketpair(void)
{
	int pair[2];

	require_sys(socketpair(AF_UNIX, SOCK_STREAM, 0, pair) == 0,
		    "create Unix socket pair");
	write_all(pair[0], "Q", 1);
	receive_byte(pair[1], 'Q');
	write_all(pair[1], "A", 1);
	receive_byte(pair[0], 'A');
	close(pair[0]);
	close(pair[1]);
}

static int bind_endpoint(const struct sockaddr *addr, socklen_t len, int type)
{
	int fd = socket(addr->sa_family, type, 0);
	require_sys(fd >= 0, "create server socket");
	require_sys(bind(fd, addr, len) == 0, "bind server address");
	return fd;
}

static int connect_to_server(int server, const struct sockaddr *addr,
			     socklen_t len, int type)
{
	struct sockaddr_storage bound;
	socklen_t bound_len = sizeof(bound);
	int client = socket(addr->sa_family, type, 0);
	require_sys(client >= 0, "create client socket");

	// IP peers use the assigned port. Check the returned address before
	// connecting so an erroneous bind to another interface cannot pass.
	if (addr->sa_family != AF_UNIX) {
		require_sys(getsockname(server, (struct sockaddr *)&bound,
					&bound_len) == 0,
			    "get bound address");
		expect(bound_len == len && bound.ss_family == addr->sa_family,
		       "unexpected bound address length or family");
		if (addr->sa_family == AF_INET) {
			const struct sockaddr_in *actual =
				(const struct sockaddr_in *)&bound;
			const struct sockaddr_in *requested =
				(const struct sockaddr_in *)addr;
			expect(actual->sin_addr.s_addr ==
				       requested->sin_addr.s_addr,
			       "server lost its IPv4 loopback address");
		} else {
			const struct sockaddr_in6 *actual =
				(const struct sockaddr_in6 *)&bound;
			const struct sockaddr_in6 *requested =
				(const struct sockaddr_in6 *)addr;
			expect(!memcmp(&actual->sin6_addr,
				       &requested->sin6_addr,
				       sizeof(actual->sin6_addr)),
			       "server lost its IPv6 loopback address");
		}
		addr = (const struct sockaddr *)&bound;
	}

	require_sys(connect(client, addr, len) == 0, "connect to server");
	return client;
}

static void test_stream(const struct sockaddr *addr, socklen_t len)
{
	int listener = bind_endpoint(addr, len, SOCK_STREAM);
	require_sys(listen(listener, 1) == 0, "listen on stream socket");

	pid_t child = fork();
	require_sys(child >= 0, "fork stream client");
	if (child == 0) {
		alarm(TIMEOUT_SECONDS);
		int client =
			connect_to_server(listener, addr, len, SOCK_STREAM);
		close(listener);
		write_all(client, "Q", 1);
		receive_byte(client, 'A');
		_exit(0);
	}

	int peer = accept(listener, NULL, NULL);
	require_sys(peer >= 0, "accept client connection");
	receive_byte(peer, 'Q');
	write_all(peer, "A", 1);
	close(peer);
	close(listener);

	int status;
	require_sys(waitpid(child, &status, 0) == child,
		    "wait for stream client");
	expect(WIFEXITED(status) && WEXITSTATUS(status) == 0,
	       "stream client failed (wait status %#x)", status);
}

static void test_datagram(const struct sockaddr *addr, socklen_t len)
{
	struct sockaddr_storage from;
	socklen_t from_len = sizeof(from);
	int server = bind_endpoint(addr, len, SOCK_DGRAM);
	int client = connect_to_server(server, addr, len, SOCK_DGRAM);
	char byte;
	write_all(client, "Q", 1);
	ssize_t received = recvfrom(server, &byte, 1, 0,
				    (struct sockaddr *)&from, &from_len);
	require_sys(received >= 0, "receive request datagram");
	expect(received == 1 && byte == 'Q', "unexpected request datagram");
	const struct sockaddr_in *sender = (const struct sockaddr_in *)&from;
	expect(from_len == sizeof(*sender) && from.ss_family == AF_INET &&
		       sender->sin_addr.s_addr == htonl(INADDR_LOOPBACK) &&
		       sender->sin_port != 0,
	       "unexpected IPv4 datagram source");
	require_sys(sendto(server, "A", 1, 0, (struct sockaddr *)&from,
			   from_len) == 1,
		    "reply to datagram sender");
	receive_byte(client, 'A');
	close(client);
	close(server);
}

static void test_missing_route(void)
{
	// TEST-NET-1 lies outside all routes on a loopback-only system. A UDP
	// connect performs the route lookup without sending a datagram.
	struct sockaddr_in remote = { .sin_family = AF_INET,
				      .sin_port = htons(9) };
	expect(inet_pton(AF_INET, "192.0.2.1", &remote.sin_addr) == 1,
	       "invalid TEST-NET-1 destination");
	int fd = socket(AF_INET, SOCK_DGRAM, 0);
	require_sys(fd >= 0, "create datagram socket for route lookup");
	int ret = connect(fd, (struct sockaddr *)&remote, sizeof(remote));
	expect(ret == -1 && errno == ENETUNREACH,
	       "expected ENETUNREACH for external address, got %d (%s)", ret,
	       ret < 0 ? strerror(errno) : "success");
	close(fd);
}

int main(void)
{
	struct sockaddr_un unix_addr = { .sun_family = AF_UNIX,
					 .sun_path = "server.sock" };
	struct sockaddr_in ipv4 = { .sin_family = AF_INET,
				    .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
	struct sockaddr_in6 ipv6 = { .sin6_family = AF_INET6,
				     .sin6_addr = IN6ADDR_LOOPBACK_INIT };

	alarm(TIMEOUT_SECONDS);
	test_socketpair();
	require_sys(mkdir("scratch", 0700) == 0, "create temporary mountpoint");
	require_sys(mount("tmpfs", "scratch", "tmpfs", 0, NULL) == 0,
		    "mount tmpfs");
	require_sys(chdir("scratch") == 0, "enter tmpfs");
	int file = open("message", O_RDWR | O_CREAT | O_EXCL, 0600);
	require_sys(file >= 0, "create tmpfs file");
	write_all(file, "F", 1);
	require_sys(lseek(file, 0, SEEK_SET) == 0, "rewind tmpfs file");
	receive_byte(file, 'F');
	close(file);
	test_stream((struct sockaddr *)&unix_addr, sizeof(unix_addr));
	require_sys(chdir("..") == 0, "leave tmpfs");
	require_sys(umount("scratch") == 0, "unmount tmpfs");
	expect(access("scratch/message", F_OK) == -1 && errno == ENOENT,
	       "tmpfs file remained visible after unmount");
	require_sys(rmdir("scratch") == 0, "remove temporary mountpoint");

	test_stream((struct sockaddr *)&ipv4, sizeof(ipv4));
	test_datagram((struct sockaddr *)&ipv4, sizeof(ipv4));
	test_stream((struct sockaddr *)&ipv6, sizeof(ipv6));
	test_missing_route();
	record(1, "PORT Unix sockets, IPv4/IPv6 loopback and tmpfs passed\n");
	return 0;
}
