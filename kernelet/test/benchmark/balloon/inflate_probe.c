// SPDX-License-Identifier: GPL-2.0
// Guest probe for measuring balloon growth, reclaim, and warm-touch latency.

#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>
#include <unistd.h>

#define PAGE_BYTES 4096UL

static double elapsed_ms(struct timespec a, struct timespec b)
{
	return (double)(b.tv_sec - a.tv_sec) * 1000.0 +
	       (double)(b.tv_nsec - a.tv_nsec) / 1000000.0;
}

static double touch_and_free(size_t mib, unsigned char seed)
{
	size_t bytes = mib << 20;
	struct timespec t0, t1;
	unsigned char *buf;

	clock_gettime(CLOCK_MONOTONIC, &t0);
	buf = mmap(NULL, bytes, PROT_READ | PROT_WRITE,
		   MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (buf == MAP_FAILED) {
		fprintf(stderr, "inflate_probe: mmap(%zu MiB): %s\n", mib,
			strerror(errno));
		exit(1);
	}
	for (size_t off = 0; off < bytes; off += PAGE_BYTES)
		buf[off] = (unsigned char)(seed + (off >> 12));
	clock_gettime(CLOCK_MONOTONIC, &t1);
	if (munmap(buf, bytes) != 0) {
		fprintf(stderr, "inflate_probe: munmap(%zu MiB): %s\n", mib,
			strerror(errno));
		exit(1);
	}
	return elapsed_ms(t0, t1);
}

int main(int argc, char **argv)
{
	int warmup_only = 0;
	size_t mib = 0;
	double t0, t1, t2;
	char ch;

	if (argc < 2 || argc > 3) {
		fprintf(stderr, "usage: inflate_probe <mib> [--warmup]\n");
		return 2;
	}
	mib = strtoull(argv[1], NULL, 10);
	if (argc == 3) {
		if (strcmp(argv[2], "--warmup") == 0) {
			warmup_only = 1;
		} else {
			fprintf(stderr, "unknown option: %s\n", argv[2]);
			return 2;
		}
	}
	if (mib == 0) {
		if (warmup_only) {
			printf("BALLOON-BENCH-WARM 0\n");
			fflush(stdout);
		}
		return 0;
	}

	t0 = touch_and_free(mib, 1);
	if (warmup_only) {
		printf("BALLOON-BENCH-WARM %.3f\n", t0);
		fflush(stdout);
		return 0;
	}

	printf("BALLOON-BENCH-READY %zu %.3f\n", mib, t0);
	fflush(stdout);
	if (read(STDIN_FILENO, &ch, 1) != 1) {
		fprintf(stderr, "inflate_probe: failed waiting for host ack\n");
		return 1;
	}
	t1 = touch_and_free(mib, 2);
	t2 = touch_and_free(mib, 3);
	printf("INFLATE-RESULT mib=%zu touch0_ms=%.3f touch1_ms=%.3f touch2_ms=%.3f\n",
	       mib, t0, t1, t2);
	fflush(stdout);
	return 0;
}
