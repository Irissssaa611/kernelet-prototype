// SPDX-License-Identifier: GPL-2.0
// The temporary agent transport uses two nonblocking connected Unix streams.

#include <linux/net.h>
#include <net/sock.h>

#include "kernelet.h"

// The caller owns every acquired socket, including on partial failure.
int klet_agent_get(int control_fd, int io_fd, struct socket **socks)
{
	int fds[KLET_AGENT_CHANNELS] = {
		[KLET_AGENT_CONTROL] = control_fd,
		[KLET_AGENT_IO] = io_fd,
	};
	int i, err;

	for (i = 0; i < ARRAY_SIZE(fds); i++) {
		socks[i] = sockfd_lookup(fds[i], &err);
		if (!socks[i])
			return err;
		if (socks[i]->type != SOCK_STREAM || !socks[i]->sk ||
		    socks[i]->sk->sk_family != AF_UNIX ||
		    socks[i]->state != SS_CONNECTED)
			return -EINVAL;
	}
	return socks[KLET_AGENT_CONTROL] == socks[KLET_AGENT_IO] ? -EINVAL : 0;
}

void klet_agent_put(struct socket **socks)
{
	int i;

	for (i = 0; i < KLET_AGENT_CHANNELS; i++)
		if (socks[i])
			sockfd_put(socks[i]);
}

// After the last carrier exits both peers must see EOF before final teardown.
void klet_agent_shutdown(struct klet_inst *inst)
{
	int i;

	for (i = 0; i < KLET_AGENT_CHANNELS; i++)
		if (inst->agent_sockets[i])
			kernel_sock_shutdown(inst->agent_sockets[i], SHUT_RDWR);
}

s64 klet_agent_xfer(struct klet_inst *inst, u64 channel, u64 send, void *buf,
		    u64 size)
{
	struct kvec vec = { buf, size };
	struct msghdr msg = { .msg_flags = MSG_DONTWAIT | MSG_NOSIGNAL };
	struct socket *sock;

	if (channel >= KLET_AGENT_CHANNELS || size > 4096)
		return -EINVAL;
	sock = inst->agent_sockets[channel];
	if (!sock)
		return -ENODEV;
	if (send)
		return kernel_sendmsg(sock, &msg, &vec, 1, size);
	return kernel_recvmsg(sock, &msg, &vec, 1, size, MSG_DONTWAIT);
}
