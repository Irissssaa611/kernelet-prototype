// SPDX-License-Identifier: MPL-2.0
// Exercise the benchmark transport loop on small native socket buffers.
#define main benchmark_main
#include "vsock-bench.c"
#undef main
#include <assert.h>
#include <sys/wait.h>

int main(int argc, char **argv)
{
	if (argc == 2 && !strcmp(argv[1], "--help")) {
		puts("Usage: test-roundtrip-native; exchange a 16 MiB message through small socket buffers");
		return 0;
	}
	assert(argc == 1);
	alarm(10);
	int pair[2], capacity = 4096;
	assert(!socketpair(AF_UNIX, SOCK_STREAM, 0, pair));
	for (int i = 0; i < 2; i++)
		assert(!setsockopt(pair[i], SOL_SOCKET, SO_SNDBUF, &capacity,
				   sizeof(capacity)));
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		unsigned char buf[16384];
		close(pair[0]);
		for (;;) {
			ssize_t n = receive(pair[1], buf, sizeof(buf));
			if (!n)
				break;
			send_all(pair[1], buf, n);
		}
		close(pair[1]);
		_exit(0);
	}
	close(pair[1]);
	size_t size = 16 * 1024 * 1024;
	unsigned char *sent = malloc(size), *reply = malloc(size);
	assert(sent && reply);
	for (size_t i = 0; i < size; i++)
		sent[i] = pattern_byte(i);
	exchange(pair[0], sent, reply, 64);
	assert(!memcmp(sent, reply, 64));
	exchange(pair[0], sent, reply, size);
	assert(!memcmp(sent, reply, size));
	assert(!(fcntl(pair[0], F_GETFL) & O_NONBLOCK));
	close(pair[0]);
	int status;
	assert(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
	       !WEXITSTATUS(status));
	free(sent);
	free(reply);
	puts("PASS native roundtrip larger than both socket buffers");
	return 0;
}
