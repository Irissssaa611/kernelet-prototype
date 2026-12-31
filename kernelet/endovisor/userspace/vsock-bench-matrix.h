// SPDX-License-Identifier: MPL-2.0
#ifndef VSOCK_BENCH_MATRIX_H
#define VSOCK_BENCH_MATRIX_H

// Both transports run these guest/host modes with the same workload and ports.
struct vsock_case {
	const char *guest, *host, *size, *bytes, *port;
};
static const struct vsock_case vsock_cases[] = {
	{ "source", "sink", "4096", "8589934592", "9000" },
	{ "source", "sink", "16384", "8589934592", "9001" },
	{ "source", "sink", "65536", "8589934592", "9002" },
	{ "source", "sink", "262144", "8589934592", "9003" },
	{ "source", "sink", "1048576", "8589934592", "9004" },
	{ "sink", "source", "4096", "8589934592", "9005" },
	{ "sink", "source", "16384", "8589934592", "9006" },
	{ "sink", "source", "65536", "8589934592", "9007" },
	{ "sink", "source", "262144", "8589934592", "9008" },
	{ "sink", "source", "1048576", "8589934592", "9009" },
	{ "roundtrip", "echo", "64", "12800000", "9010" },
};
#define VSOCK_CASE_COUNT (sizeof(vsock_cases) / sizeof(vsock_cases[0]))
#endif
