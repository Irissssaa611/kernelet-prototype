// SPDX-License-Identifier: MPL-2.0

#define _GNU_SOURCE
#include "../../common/test.h"

#include <sched.h>
#include <sys/syscall.h>
#include <unistd.h>

FN_TEST(getcpu)
{
	struct int_pair {
		unsigned int first;
		unsigned int second;
	};

	struct int_pair cpu = { .first = 0xdeadbeef, .second = 0xbeefdead };
	struct int_pair node = { .first = 0xbeefdead, .second = 0xdeadbeef };

	// Use `syscall()` here because `getcpu()` from glibc may not use
	// the system call to retrieve CPU information.
	TEST_SUCC(syscall(SYS_getcpu, NULL, NULL));

	// Our CI has a maximum of 4 CPUs, and NUMA support is not yet
	// available. Update these conditions if we have more than 4 CPUs
	// or if NUMA support is added.
	TEST_RES(syscall(SYS_getcpu, &cpu, &node),
		 cpu.first < 4 && cpu.second == 0xbeefdead && node.first == 0 &&
			 node.second == 0xdeadbeef);
}
END_TEST()

FN_TEST(getcpu_with_pinned_affinity)
{
	cpu_set_t allowed;
	TEST_SUCC(sched_getaffinity(0, sizeof(allowed), &allowed));

	unsigned int cpu;
	TEST_RES(syscall(SYS_getcpu, &cpu, NULL, NULL),
		 _ret == 0 && cpu < CPU_SETSIZE && CPU_ISSET(cpu, &allowed));
	cpu_set_t pinned;
	CPU_ZERO(&pinned);
	CPU_SET(cpu, &pinned);
	TEST_SUCC(sched_setaffinity(0, sizeof(pinned), &pinned));

	TEST_RES(sched_getcpu(), _ret == (int)cpu);

	TEST_SUCC(sched_setaffinity(0, sizeof(allowed), &allowed));
}
END_TEST()
