// SPDX-License-Identifier: MPL-2.0
// Small libc wrapper, including a fallback for initramfs without devtmpfs nodes.
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <sys/ioctl.h>
#include <sys/stat.h>
#include <sys/sysmacros.h>
#include <unistd.h>
#include "klet_vsock.h"

int klet_vsock_open(int flags)
{
	int fd = open("/dev/klet-vsock", O_RDWR | flags);
	unsigned int major, minor;
	FILE *dev;

	if (fd >= 0 || errno != ENOENT)
		return fd;
	dev = fopen("/sys/class/misc/klet-vsock/dev", "r");
	if (!dev)
		return -1;
	if (fscanf(dev, "%u:%u", &major, &minor) != 2) {
		fclose(dev);
		errno = ENODEV;
		return -1;
	}
	fclose(dev);
	if (mknod("/dev/klet-vsock", S_IFCHR | 0600, makedev(major, minor)) &&
	    errno != EEXIST)
		return -1;
	return open("/dev/klet-vsock", O_RDWR | flags);
}
int klet_vsock_bind(int fd, uint32_t port)
{
	return ioctl(fd, KLET_VSOCK_BIND, &port);
}
int klet_vsock_listen(int fd, uint32_t backlog)
{
	return ioctl(fd, KLET_VSOCK_LISTEN, &backlog);
}
int klet_vsock_accept(int fd, int flags, struct klet_vsock_addr *peer)
{
	struct klet_vsock_accept a = { .flags = flags };

	if (ioctl(fd, KLET_VSOCK_ACCEPT, &a))
		return -1;
	if (peer)
		*peer = a.peer;
	return a.fd;
}
int klet_vsock_connect(int fd, uint32_t cid, uint32_t port)
{
	struct klet_vsock_addr a = { .cid = cid, .port = port };

	return ioctl(fd, KLET_VSOCK_CONNECT, &a);
}
int klet_vsock_shutdown(int fd, int how)
{
	uint32_t value = how;

	return ioctl(fd, KLET_VSOCK_SHUTDOWN, &value);
}
int klet_vsock_getname(int fd, struct klet_vsock_addr *address)
{
	return ioctl(fd, KLET_VSOCK_GETNAME, address);
}
int klet_vsock_getpeername(int fd, struct klet_vsock_addr *address)
{
	return ioctl(fd, KLET_VSOCK_GETPEERNAME, address);
}
