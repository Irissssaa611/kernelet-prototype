// SPDX-License-Identifier: MPL-2.0
#ifndef KLET_VSOCK_UAPI_H
#define KLET_VSOCK_UAPI_H
#include <linux/ioctl.h>
#include <linux/types.h>
#include "typedio_abi_generated.h"

#define KLET_VSOCK_CID_HOST TIO_VSOCK_HOST_CID
#define KLET_VSOCK_CID_MIN_GUEST TIO_VSOCK_FIRST_GUEST_CID
#define KLET_VSOCK_CID_ANY TIO_VSOCK_CID_ANY

// `/dev/klet-vsock` is a stream endpoint in CID 2.
// Opening the device creates an unbound endpoint; `O_NONBLOCK` controls waits.
// Device-node permissions control access to all attached CIDs and host ports.
// The default mode is 0600; no separate privileged-port namespace is imposed.
// Interfaces are experimental and share `KLET_VERSION` (currently 0).
struct klet_vsock_addr {
	__u32 cid;
	__u32 port;
};

struct klet_vsock_accept {
	__u32 flags;
	__s32 fd;
	struct klet_vsock_addr peer;
};

#define KLET_VSOCK_IOC 0xb8
// The ioctl for binding a host port.
// Argument: `__u32` port; zero allocates an ephemeral port, `UINT_MAX` is invalid.
// Returns zero, `EADDRINUSE` for a conflicting port, or `EINVAL` for invalid state.
#define KLET_VSOCK_BIND _IOW(KLET_VSOCK_IOC, 0, __u32)

// The ioctl for listening on a bound endpoint.
// Argument: `__u32` backlog (1..128).
// Returns zero or `EINVAL`.
#define KLET_VSOCK_LISTEN _IOW(KLET_VSOCK_IOC, 1, __u32)

// The ioctl for accepting one connection.
// Input flags permit only `O_NONBLOCK | O_CLOEXEC`, for the returned descriptor.
// Output fd and peer are written before installing the descriptor.
// The listener's `O_NONBLOCK` controls waiting: empty means `EAGAIN` or a signal-interruptible wait.
// Failure closes the undelivered connection and leaks no fd.
#define KLET_VSOCK_ACCEPT _IOWR(KLET_VSOCK_IOC, 2, struct klet_vsock_accept)

// The ioctl for connecting to a CID and port.
// Argument: `klet_vsock_addr`.
// An unbound endpoint gets an ephemeral local port.
// Returns zero on establishment, `EINPROGRESS` for a nonblocking pending connect,
// `EHOSTUNREACH` for an unknown CID, `ECONNREFUSED` for refusal/backlog exhaustion,
// or `ECONNRESET` if the peer dies.
// Poll reports `OUT/ERR` after pending completion.
// Repeating `CONNECT` queries the pending/result state;
// it never starts a second attempt.
// A failed endpoint must be closed and reopened before retrying.
#define KLET_VSOCK_CONNECT _IOW(KLET_VSOCK_IOC, 3, struct klet_vsock_addr)

// The ioctl for shutting down a connected direction.
// Argument: `__u32` how: 0 receive, 1 send, 2 both (the socket SHUT_* values).
// Published send bytes drain before `EOF`.
// Further writes return `EPIPE`; reset returns `ECONNRESET`.
// Returns zero, `EINVAL` for how, or `ENOTCONN`.
#define KLET_VSOCK_SHUTDOWN _IOW(KLET_VSOCK_IOC, 4, __u32)

// The ioctl for querying the local address, including an ephemeral port.
// Argument/output: `klet_vsock_addr`; returns zero or `EFAULT`.
#define KLET_VSOCK_GETNAME _IOR(KLET_VSOCK_IOC, 5, struct klet_vsock_addr)

// The ioctl for querying the peer address.
// Argument/output: `klet_vsock_addr`; returns zero or `ENOTCONN`/`EFAULT`.
#define KLET_VSOCK_GETPEERNAME _IOR(KLET_VSOCK_IOC, 6, struct klet_vsock_addr)
// Read/write return an available prefix; zero-length operations return zero.
// Empty/full open directions block interruptibly,
// or return `EAGAIN` under `O_NONBLOCK`.
// Read drains to `EOF` after peer send shutdown.
// Write sends `SIGPIPE` and returns `EPIPE` after closure.
// Copy faults return a copied prefix or `EFAULT`.
// A concurrent reset can reject publication after copying (`ECONNRESET`).
// Poll supports `IN/OUT/RDHUP/HUP/ERR`.
// Closing releases bindings and both roles.
// Open files and retained pipe storage pin the module; unload reports `EAGAIN`
// until files, attachments, and deferred cleanup have ended.
#endif
