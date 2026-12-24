// SPDX-License-Identifier: MPL-2.0
#ifndef ASTERINAS_FIXTURE_H
#define ASTERINAS_FIXTURE_H

// Values reported by guest PID 1 and checked by the host.
enum {
	CONSOLE_PAYLOAD_BYTES = 600,
	EXCHANGE_TOKEN = 73,
	// The fixed grant covers the kernel heap, including socket buffers.
	GRANT_BYTES = 16U << 20
};

// The driver and guest execute on the same x86-64 machine. The image requires
// a stable TSC synchronized across its carriers. Order the sample against
// earlier and later operations so it also orders teardown and marker reads.
// Intel SDM, Vol. 2, RDTSC: the first LFENCE waits for earlier execution;
// the second keeps subsequent instructions from starting before the sample.
static inline unsigned long long sample_tsc(void)
{
	unsigned int lo, hi;
	__asm__ volatile("lfence; rdtsc; lfence"
			 : "=a"(lo), "=d"(hi)
			 :
			 : "memory");
	return ((unsigned long long)hi << 32) | lo;
}

#endif
