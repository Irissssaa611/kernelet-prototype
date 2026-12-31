// SPDX-License-Identifier: MPL-2.0
#ifndef KLET_VSOCK_HELPER_H
#define KLET_VSOCK_HELPER_H
#include <stdint.h>
#include "../uapi/klet_vsock.h"
int klet_vsock_open(int flags);
int klet_vsock_bind(int fd, uint32_t port);
int klet_vsock_listen(int fd, uint32_t backlog);
int klet_vsock_accept(int fd, int flags, struct klet_vsock_addr *peer);
int klet_vsock_connect(int fd, uint32_t cid, uint32_t port);
int klet_vsock_shutdown(int fd, int how);
int klet_vsock_getname(int fd, struct klet_vsock_addr *address);
int klet_vsock_getpeername(int fd, struct klet_vsock_addr *address);
#endif
