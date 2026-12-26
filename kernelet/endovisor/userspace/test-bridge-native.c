// SPDX-License-Identifier: MPL-2.0
// Substitute native sockets for the device control calls; run the actual bridge.
#define KLET_CONNECT
#define main bridge_main
#include "klet-vsock-bridge.c"
#undef main
#include <assert.h>

static int bridge_socket;
int klet_vsock_open(int flags)
{
	(void)flags;
	return dup(bridge_socket);
}
int klet_vsock_connect(int fd, uint32_t cid, uint32_t port)
{
	(void)fd;
	(void)cid;
	(void)port;
	return 0;
}
int klet_vsock_shutdown(int fd, int how)
{
	return shutdown(fd, how);
}
static void test_upload(int broken_input)
{
	int pair[2], capacity = 4096;
	assert(!socketpair(AF_UNIX, SOCK_STREAM, 0, pair));
	assert(!setsockopt(pair[0], SOL_SOCKET, SO_SNDBUF, &capacity,
			   sizeof(capacity)));
	FILE *input = tmpfile();
	assert(input);
	char chunk[4096];
	memset(chunk, 'x', sizeof(chunk));
	for (int i = 0; i < 256; i++)
		assert(fwrite(chunk, sizeof(chunk), 1, input) == 1);
	rewind(input);
	pid_t child = fork();
	assert(child >= 0);
	if (!child) {
		close(pair[1]);
		bridge_socket = pair[0];
		int from = broken_input ? open("/", O_RDONLY | O_DIRECTORY) :
					  fileno(input);
		int output = open("/dev/null", O_WRONLY);
		assert(from >= 0 && output >= 0);
		assert(dup2(from, STDIN_FILENO) == STDIN_FILENO);
		assert(dup2(output, STDOUT_FILENO) == STDOUT_FILENO);
		char *args[] = { "bridge", "3", "8000", NULL };
		_exit(bridge_main(3, args));
	}
	close(pair[0]);
	// Receive EOF precedes most of the upload, which must continue independently.
	assert(!shutdown(pair[1], SHUT_WR));
	size_t received = 0;
	ssize_t n;
	while ((n = read(pair[1], chunk, sizeof(chunk))) > 0) {
		for (ssize_t i = 0; i < n; i++)
			assert(chunk[i] == 'x');
		received += n;
	}
	assert(n == 0);
	assert(received == (broken_input ? 0 : 1024 * 1024));
	close(pair[1]);
	fclose(input);
	int status;
	assert(waitpid(child, &status, 0) == child && WIFEXITED(status));
	assert(WEXITSTATUS(status) == (broken_input ? 1 : 0));
}
int main(int argc, char **argv)
{
	if (argc == 2 && !strcmp(argv[1], "--help")) {
		puts("Usage: test-bridge-native; check independent half-close and upload error propagation");
		return 0;
	}
	assert(argc == 1);
	alarm(10);
	test_upload(0);
	test_upload(1);
	puts("PASS native bridge half-close and transmit status");
	return 0;
}
