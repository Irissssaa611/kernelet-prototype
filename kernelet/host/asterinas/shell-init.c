// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <sys/mount.h>
#include <sys/reboot.h>
#include <sys/wait.h>
#include <unistd.h>

// A successful exec closes this descriptor. A child setup failure writes its
// errno, so PID 1 can distinguish it from the status of a working shell.
static int startup_error_fd = -1;

static void check(int ok, const char *operation)
{
	if (!ok) {
		int error = errno;
		perror(operation);
		if (startup_error_fd >= 0) {
			ssize_t n;
			do {
				n = write(startup_error_fd, &error,
					  sizeof(error));
			} while (n < 0 && errno == EINTR);
		}
		_exit(1);
	}
}

// Expose the applets provided by the BusyBox binary in this archive.
static void install_applets(void)
{
	FILE *list = fopen("/applets", "r");
	char name[NAME_MAX + 2];
	check(list != NULL, "open /applets");
	check(chdir("/bin") == 0, "enter /bin");
	while (fgets(name, sizeof(name), list)) {
		name[strcspn(name, "\n")] = 0;
		if (strcmp(name, "busybox") == 0)
			continue;
		check(symlink("busybox", name) == 0, name);
	}
	check(!ferror(list), "read /applets");
	fclose(list);
	check(chdir("/") == 0, "enter /");
}

int main(void)
{
	pid_t shell, reaped;
	int status, startup[2], error;
	ssize_t n;

	check(mount("devtmpfs", "/dev", "devtmpfs", 0, NULL) == 0,
	      "mount /dev");
	check(mount("proc", "/proc", "proc", 0, NULL) == 0, "mount /proc");
	check(mount("sysfs", "/sys", "sysfs", 0, NULL) == 0, "mount /sys");
	install_applets();
	check(pipe2(startup, O_CLOEXEC) == 0, "create shell startup pipe");
	shell = fork();
	check(shell >= 0, "fork shell");
	if (!shell) {
		close(startup[0]);
		startup_error_fd = startup[1];
		check(setsid() >= 0, "create shell session");
		int tty = open("/dev/ttyS0", O_RDWR | O_NOCTTY);
		check(tty >= 0, "open /dev/ttyS0");
		check(ioctl(tty, TIOCSCTTY, 0) == 0,
		      "acquire controlling terminal");
		for (int fd = 0; fd < 3; fd++)
			check(dup2(tty, fd) == fd, "attach shell terminal");
		if (tty > STDERR_FILENO)
			close(tty);
		char *const args[] = { "busybox", "ash", "-i", NULL };
		char *const env[] = { "PATH=/bin", "HOME=/", "TERM=vt100",
				      "PS1=asterinas# ", NULL };
		execve("/bin/busybox", args, env);
		check(0, "exec BusyBox ash");
	}

	close(startup[1]);
	do {
		n = read(startup[0], &error, sizeof(error));
	} while (n < 0 && errno == EINTR);
	check(n >= 0, "read shell startup result");
	close(startup[0]);
	if (n) {
		errno = error;
		check(0, "start interactive shell");
	}

	// Reap background jobs orphaned by the shell as well as the shell itself.
	do {
		reaped = wait(&status);
		if (reaped < 0 && errno == EINTR)
			continue;
		check(reaped >= 0, "wait for shell");
	} while (reaped != shell);
	if (!WIFEXITED(status) || WEXITSTATUS(status) != 0)
		fprintf(stderr, "shell ended with wait status %#x\n", status);
	check(reboot(RB_POWER_OFF) == 0, "power off Asterinas");
	return 1;
}
