// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/reboot.h>
#include <sys/wait.h>
#include <unistd.h>

static void check(int ok, const char *what)
{
	if (!ok) {
		fprintf(stderr, "TYPEDIO-VSOCK-BENCH: FAIL %s errno=%d\n", what,
			errno);
		exit(1);
	}
}
static void wait_ok(pid_t child)
{
	int status;
	check(waitpid(child, &status, 0) == child && WIFEXITED(status) &&
		      !WEXITSTATUS(status),
	      "child status");
}
int main(int argc, char **argv)
{
	static const char *sizes[] = { "4096", "16384", "65536", "262144",
				       "1048576" };
	if (argc == 2 && !strcmp(argv[1], "--help")) {
		puts("Usage: typedio-vsock-bench-run (paired guest/host matrix; 8 GiB per direction/size plus 200000 round trips)");
		return 0;
	}
	setvbuf(stdout, NULL, _IONBF, 0);
	alarm(600);
#ifdef TEST_HOST
	pid_t children[11];
#endif
	for (int i = 0; i < 11; i++) {
		char port[16];
		snprintf(port, sizeof(port), "%d", 9000 + i);
		const char *size = i == 10 ? "64" : sizes[i % 5];
		const char *bytes = i == 10 ? "12800000" : "8589934592";
		pid_t child = fork();
		check(child >= 0, "fork peer");
		if (!child) {
#ifdef TEST_HOST
			const char *mode = i == 10 ? "echo" :
					   i < 5   ? "sink" :
						     "source";
			execl("/klet-vsock-bench", "klet-vsock-bench", mode,
			      "listen", port, "--size", size, "--bytes", bytes,
			      "--fast", NULL);
#else
			const char *mode = i == 10 ? "roundtrip" :
					   i < 5   ? "source" :
						     "sink";
			execl("/vsock_bench", "vsock_bench", mode, "connect",
			      "2", port, "--size", size, "--bytes", bytes,
			      "--fast", NULL);
#endif
			check(0, "exec benchmark");
		}
#ifdef TEST_HOST
		children[i] = child;
#else
		wait_ok(child);
#endif
	}
#ifdef TEST_HOST
	// All listeners start while the image is still booting. There are no timed
	// regions in the controller; child benchmarks time established connections.
	pid_t guest = fork();
	check(guest >= 0, "fork launcher");
	if (!guest) {
		execl("/vsock-launch", "vsock-launch", NULL);
		check(0, "exec launcher");
	}
	wait_ok(guest);
	for (int i = 0; i < 11; i++)
		wait_ok(children[i]);
	puts("TYPEDIO-VSOCK-BENCH: PASS host ALL");
#else
	puts("TYPEDIO-VSOCK-BENCH: PASS guest ALL");
	puts("KLET-WORKLOAD-EXIT 0");
	fflush(NULL);
	reboot(RB_POWER_OFF);
#endif
	return 0;
}
