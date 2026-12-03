// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <fcntl.h>
#include <sys/ioctl.h>

#include "test.h"

int main(int argc, char **argv)
{
	int tty = open("/dev/tty", O_RDWR);
	struct winsize size;

	pid_t group = getpgrp();
	require_sys(tty >= 0, "open controlling terminal");
	pid_t foreground = tcgetpgrp(tty);
	require_sys(foreground >= 0, "read foreground process group");
	expect(group == getpid() && foreground == group,
	       "foreground job: pid=%d group=%d tty foreground=%d", getpid(),
	       group, foreground);
	expect(argc == 2, "foreground utility expected one argument, got %d",
	       argc - 1);
	if (strcmp(argv[1], "size") == 0) {
		require_sys(ioctl(tty, TIOCGWINSZ, &size) == 0,
			    "read PTY geometry");
		expect(size.ws_row == 37 && size.ws_col == 103,
		       "PTY geometry: expected 37x103, got %ux%u", size.ws_row,
		       size.ws_col);
		puts("GEOMETRY-37x103");
		return 0;
	}
	expect(strcmp(argv[1], "wait") == 0,
	       "unexpected foreground utility argument %s", argv[1]);
	write_all(1, "FOREGROUND-READY\n", sizeof("FOREGROUND-READY\n") - 1);
	for (;;)
		pause();
}
