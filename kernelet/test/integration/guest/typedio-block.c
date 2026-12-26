// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef BLKGETSIZE64
#define BLKGETSIZE64 _IOR(0x12, 114, size_t)
#endif
#define MAX_IO (128 * 1024)
static unsigned char write_buf[MAX_IO] __attribute__((aligned(4096)));
static unsigned char read_buf[MAX_IO] __attribute__((aligned(4096)));
static bool child_process;

static void finish(int status)
{
	if (child_process)
		_exit(status);
	printf("KLET-WORKLOAD-EXIT %d\n", status);
	fflush(NULL);
	reboot(RB_POWER_OFF);
	_exit(status);
}

static void fail(const char *fmt, ...)
{
	va_list args;
	int saved = errno;

	printf("TYPEDIO-BLOCK: FAIL pid=%d ", getpid());
	va_start(args, fmt);
	vprintf(fmt, args);
	va_end(args);
	printf(" errno=%d (%s)\n", saved, strerror(saved));
	finish(1);
}

static void check(bool ok, const char *what)
{
	if (!ok)
		fail("%s", what);
}

static void pattern(unsigned int seed, size_t len)
{
	for (size_t i = 0; i < len; i++)
		write_buf[i] = (i * 73 + (i >> 7) + seed * 29) & 255;
}

static void verify(int fd, off_t offset, size_t len, unsigned int seed)
{
	ssize_t n;

	pattern(seed, len);
	memset(read_buf, 0x93, len);
	n = pread(fd, read_buf, len, offset);
	if (n != (ssize_t)len)
		fail("pread offset=%lld length=%zu returned=%zd",
		     (long long)offset, len, n);
	for (size_t i = 0; i < len; i++)
		if (read_buf[i] != write_buf[i])
			fail("mismatch offset=%lld length=%zu byte=%zu expected=%02x actual=%02x seed=%u",
			     (long long)offset, len, i, write_buf[i],
			     read_buf[i], seed);
}

static void round_trip(int fd, off_t offset, size_t len, unsigned int seed)
{
	ssize_t n;

	pattern(seed, len);
	n = pwrite(fd, write_buf, len, offset);
	if (n != (ssize_t)len)
		fail("pwrite offset=%lld length=%zu returned=%zd",
		     (long long)offset, len, n);
	check(fsync(fd) == 0, "fsync disk");
	verify(fd, offset, len, seed);
}

static void test_patterns(int fd)
{
	static const size_t lengths[] = {
		1, 511, 512, 4096, 8192, 65536, MAX_IO
	};
	static const off_t offsets[] = { 17,	511,	4093,  12288,
					 65535, 262144, 524288 };

	for (size_t i = 0; i < sizeof(lengths) / sizeof(lengths[0]); i++)
		round_trip(fd, offsets[i], lengths[i], i + 1);
	puts("TYPEDIO-BLOCK: PASS buffered offsets and sizes, fsync and readback");
}

static void test_direct(void)
{
	int fd = open("/dev/vda", O_RDWR | O_DIRECT);

	if (fd < 0 && (errno == EINVAL || errno == EOPNOTSUPP)) {
		puts("TYPEDIO-BLOCK: SKIP O_DIRECT unsupported by block file API");
		return;
	}
	check(fd >= 0, "open O_DIRECT disk");
	round_trip(fd, 1024 * 1024, 4096, 111);
	round_trip(fd, 2 * 1024 * 1024, MAX_IO, 112);
	check(close(fd) == 0, "close O_DIRECT disk");
	puts("TYPEDIO-BLOCK: PASS O_DIRECT aligned transfers");
}

static void test_concurrent(bool direct)
{
	enum { MAX_WORKERS = 8, BUFFERED_WORKERS = 4 };
	pid_t children[MAX_WORKERS];
	static const char tokens[MAX_WORKERS];
	unsigned int workers = direct ? MAX_WORKERS : BUFFERED_WORKERS;
	int start[2];

	if (direct) {
		int fd = open("/dev/vda", O_RDWR | O_DIRECT);

		if (fd < 0 && (errno == EINVAL || errno == EOPNOTSUPP)) {
			puts("TYPEDIO-BLOCK: SKIP concurrent O_DIRECT unsupported");
			return;
		}
		check(fd >= 0, "open concurrent direct disk");
		check(close(fd) == 0, "close concurrent direct disk");
	}
	check(pipe(start) == 0, "create I/O start gate");

	fflush(NULL);
	for (unsigned int i = 0; i < workers; i++) {
		children[i] = fork();
		check(children[i] >= 0, "fork I/O worker");
		if (children[i] == 0) {
			child_process = true;
			int fd = open("/dev/vda",
				      O_RDWR | (direct ? O_DIRECT : 0));
			char token;

			check(fd >= 0, "worker open disk");
			check(close(start[1]) == 0,
			      "worker close start writer");
			check(read(start[0], &token, 1) == 1,
			      "wait I/O start gate");
			check(close(start[0]) == 0,
			      "worker close start reader");
			for (unsigned int j = 0; j < 32; j++)
				round_trip(fd,
					   (4 + i * 2) * 1024 * 1024 +
						   (j % 8) * MAX_IO,
					   MAX_IO, 1000 + i * 100 + j);
			check(close(fd) == 0, "worker close disk");
			_exit(0);
		}
	}
	check(close(start[0]) == 0, "close start reader");
	check(write(start[1], tokens, workers) == workers,
	      "release I/O workers");
	check(close(start[1]) == 0, "close start writer");
	for (unsigned int i = 0; i < workers; i++) {
		int status;

		check(waitpid(children[i], &status, 0) == children[i],
		      "wait I/O worker");
		if (!WIFEXITED(status) || WEXITSTATUS(status))
			fail("I/O worker %u pid=%d status=%#x", i, children[i],
			     status);
	}
	if (direct)
		puts("TYPEDIO-BLOCK: PASS concurrent direct writers and flushes from eight processes");
	else
		puts("TYPEDIO-BLOCK: PASS concurrent I/O from four processes");
}

static void test_bounds(int fd, uint64_t bytes)
{
	ssize_t n = pread(fd, read_buf, 4096, bytes);

	check(n == 0, "read at disk end must return EOF");
	errno = 0;
	n = pwrite(fd, write_buf, 4096, bytes);
	if (n != -1 || (errno != ENOSPC && errno != EIO && errno != EINVAL))
		fail("out-of-range write size=%llu returned=%zd",
		     (unsigned long long)bytes, n);
	puts("TYPEDIO-BLOCK: PASS out-of-range read and write");
}

static void test_readonly(int fd)
{
	check(pread(fd, read_buf, 4096, 0) == 4096, "read read-only disk");
	pattern(555, 4096);
	errno = 0;
	ssize_t n = pwrite(fd, write_buf, 4096, 0);

	// Asterinas reports a BIO that its block device refuses as EBUSY.
	if (n != -1 || (errno != EROFS && errno != EACCES && errno != EIO &&
			errno != EBUSY))
		fail("read-only write returned=%zd", n);
	unsigned char before[4096];

	memcpy(before, read_buf, sizeof(before));
	check(pread(fd, read_buf, sizeof(before), 0) == sizeof(before),
	      "reread read-only disk");
	check(memcmp(before, read_buf, sizeof(before)) == 0,
	      "read-only write changed disk");
	check(fsync(fd) == 0, "read-only flush");
	puts("TYPEDIO-BLOCK: PASS read-only rejection preserves bytes");
}

static void test_filesystem(int disk)
{
	int image = open("/ext2.img", O_RDONLY);
	off_t offset = 0;
	ssize_t n;

	check(image >= 0, "open preformatted ext2 image");
	while ((n = read(image, write_buf, sizeof(write_buf))) > 0) {
		check(pwrite(disk, write_buf, n, offset) == n,
		      "install ext2 image");
		offset += n;
	}
	check(n == 0, "read ext2 image");
	check(close(image) == 0 && fsync(disk) == 0, "flush ext2 image");
	check(mount("/dev/vda", "/mnt", "ext2", 0, NULL) == 0, "mount ext2");
	int fd = open("/mnt/pattern", O_RDWR | O_CREAT | O_TRUNC, 0644);

	check(fd >= 0, "create ext2 file");
	for (unsigned int i = 0; i < 16; i++)
		round_trip(fd, i * 65536, 65536, 800 + i);
	check(close(fd) == 0, "close ext2 file");
	check(mkdir("/mnt/directory", 0755) == 0, "mkdir ext2");
	check(rename("/mnt/pattern", "/mnt/directory/pattern") == 0,
	      "rename ext2 file");
	sync();
	check(umount("/mnt") == 0, "unmount ext2");
	check(mount("/dev/vda", "/mnt", "ext2", 0, NULL) == 0, "remount ext2");
	fd = open("/mnt/directory/pattern", O_RDONLY);
	check(fd >= 0, "open persisted ext2 file");
	for (unsigned int i = 0; i < 16; i++)
		verify(fd, i * 65536, 65536, 800 + i);
	check(close(fd) == 0 && umount("/mnt") == 0,
	      "close and unmount remounted ext2");
	puts("TYPEDIO-BLOCK: PASS ext2 create fsync unmount remount verify");
}

int main(int argc, char **argv)
{
	bool readonly = false;
	uint64_t bytes;

	setvbuf(stdout, NULL, _IONBF, 0);
	if (argc == 2 && !strcmp(argv[1], "--help")) {
		puts("Usage: typedio-block [readonly]\nDestructive PID 1 fixture for a disposable /dev/vda; needs /ext2.img.");
		return 0;
	}
	for (int i = 1; i < argc; i++)
		readonly |= strstr(argv[i], "readonly") != NULL;
	check(getpid() == 1, "fixture must be PID 1");
	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0 ||
		      errno == EBUSY,
	      "mount devtmpfs");
	int fd = open("/dev/vda", O_RDWR);

	check(fd >= 0, "open /dev/vda");
	check(ioctl(fd, BLKGETSIZE64, &bytes) == 0, "disk capacity");
	printf("TYPEDIO-BLOCK: disk bytes=%llu mode=%s\n",
	       (unsigned long long)bytes, readonly ? "readonly" : "readwrite");
	check(bytes >= 32 * 1024 * 1024, "test disk must be at least 32 MiB");
	if (readonly) {
		test_readonly(fd);
	} else {
		test_patterns(fd);
		test_direct();
		test_concurrent(false);
		test_concurrent(true);
		test_bounds(fd, bytes);
		test_filesystem(fd);
	}
	check(close(fd) == 0, "close disk");
	puts("TYPEDIO-BLOCK: PASS all");
	finish(0);
}
