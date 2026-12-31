// SPDX-License-Identifier: MPL-2.0
// Compile with KLET_CONNECT for the client, otherwise the single-client server.
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <unistd.h>
#include "klet_vsock.h"

static int copy(int from, int to)
{
	char buf[65536];
	ssize_t n, sent;

	while ((n = read(from, buf, sizeof(buf))) != 0) {
		if (n < 0) {
			if (errno == EINTR)
				continue;
			return -1;
		}
		for (ssize_t offset = 0; offset < n; offset += sent) {
			sent = write(to, buf + offset, n - offset);
			if (sent <= 0)
				return -1;
		}
	}
	return 0;
}
static uint32_t number(const char *s)
{
	char *end;
	unsigned long long n = strtoull(s, &end, 10);

	if (!*s || *end || n >= UINT32_MAX) {
		fprintf(stderr, "invalid address: %s\n", s);
		exit(2);
	}
	return n;
}
int main(int argc, char **argv)
{
	int fd, result, status;
	pid_t waited;
	pid_t child;
#ifdef KLET_CONNECT
	const char *usage = "Usage: klet-vsock-connect CID PORT\n";
	int expected = 3;
#else
	const char *usage = "Usage: klet-vsock-listen PORT\n";
	int expected = 2;
#endif
	if (argc == 2 && !strcmp(argv[1], "--help")) {
		fputs(usage, stdout);
		return 0;
	}
	if (argc != expected) {
		fputs(usage, stderr);
		return 2;
	}
	signal(SIGPIPE, SIG_IGN);
	fd = klet_vsock_open(O_CLOEXEC);
	if (fd < 0)
		goto fail;
#ifdef KLET_CONNECT
	if (klet_vsock_connect(fd, number(argv[1]), number(argv[2])))
		goto fail;
#else
	if (klet_vsock_bind(fd, number(argv[1])) || klet_vsock_listen(fd, 16))
		goto fail;
	result = klet_vsock_accept(fd, O_CLOEXEC, NULL);
	close(fd);
	fd = result;
	if (fd < 0)
		goto fail;
#endif
	child = fork();
	if (child < 0)
		goto fail;
	if (!child) {
		result = copy(STDIN_FILENO, fd);
		if (klet_vsock_shutdown(fd, SHUT_WR))
			result = -1;
		close(fd);
		_exit(result ? 1 : 0);
	}
	result = copy(fd, STDOUT_FILENO);
	close(fd);
	if (result)
		kill(child, SIGTERM);
	do {
		waited = waitpid(child, &status, 0);
	} while (waited < 0 && errno == EINTR);
	if (waited != child || !WIFEXITED(status) || WEXITSTATUS(status))
		result = -1;
	return result ? 1 : 0;
fail:
	perror("klet-vsock");
	return 1;
}
