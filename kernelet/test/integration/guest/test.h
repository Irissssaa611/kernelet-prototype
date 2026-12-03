// SPDX-License-Identifier: MPL-2.0
#ifndef ASTERINAS_TEST_H
#define ASTERINAS_TEST_H

#include <errno.h>
#include <stdio.h>
#include <stdarg.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

// One write keeps the diagnostic record intact on a line-oriented console.
static inline void record(int fd, const char *fmt, ...)
{
	char line[256];
	va_list args;
	int len;

	va_start(args, fmt);
	len = vsnprintf(line, sizeof(line), fmt, args);
	va_end(args);
	if (len < 0 || (size_t)len >= sizeof(line) ||
	    write(fd, line, len) != len)
		_exit(1);
}

static inline void require_sys(int condition, const char *operation)
{
	if (!condition) {
		record(STDERR_FILENO, "PORT FAIL %s (%s)\n", operation,
		       strerror(errno));
		_exit(1);
	}
}

static inline __attribute__((format(printf, 2, 3))) void
expect(int condition, const char *fmt, ...)
{
	if (!condition) {
		va_list args;
		char detail[192];

		va_start(args, fmt);
		vsnprintf(detail, sizeof(detail), fmt, args);
		va_end(args);
		record(STDERR_FILENO, "PORT FAIL %s\n", detail);
		_exit(1);
	}
}

static inline void expect_bytes(const char *name, const unsigned char *bytes,
				const unsigned char *expected, size_t len)
{
	for (size_t i = 0; i < len; ++i)
		expect(bytes[i] == expected[i],
		       "%s byte %zu: expected %#x, got %#x", name, i,
		       expected[i], bytes[i]);
}

static inline void expect_eof(int fd, const char *name)
{
	unsigned char byte;
	ssize_t count = read(fd, &byte, 1);
	require_sys(count >= 0, name);
	expect(count == 0, "%s: expected EOF, got another byte", name);
}

static inline void write_all(int fd, const void *data, size_t length)
{
	const unsigned char *p = data;

	while (length) {
		ssize_t count = write(fd, p, length);

		if (count < 0 && errno == EINTR)
			continue;
		require_sys(count >= 0, "write");
		expect(count > 0, "short write: %zu bytes outstanding", length);
		length -= count;
		p += count;
	}
}

static inline void read_all(int fd, void *data, size_t length)
{
	unsigned char *p = data;

	while (length) {
		ssize_t count = read(fd, p, length);

		if (count < 0 && errno == EINTR)
			continue;
		require_sys(count >= 0, "read");
		expect(count > 0, "short read: %zu bytes outstanding", length);
		length -= count;
		p += count;
	}
}

static const unsigned char payload[] = { 0, 0xa5, '\n', 0xff, 0 };
static const unsigned char output[] = { 0xfe, 0x00, 0x71 };
static const unsigned char diagnostic[] = { 0xa3, 0xa4, 0x07 };

#endif
