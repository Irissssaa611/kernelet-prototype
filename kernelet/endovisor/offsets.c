// SPDX-License-Identifier: GPL-2.0
// Keep the stack switch in sync with the configured carrier layout.
#include <linux/kbuild.h>

#include "kernelet.h"

int main(void)
{
	OFFSET(CARRIER_FLAT_ENTRY, klet_carrier, hooks.flat_entry);
	OFFSET(CARRIER_LINUX_SP, klet_carrier, linux_sp);
	OFFSET(CARRIER_CORO_SP, klet_carrier, coro_sp);
	OFFSET(CARRIER_VREC, klet_carrier, vrec);
	OFFSET(CARRIER_DEADLINE, klet_carrier, slice_deadline_ns);
	DEFINE(RUN_SYSCALL, KLET_RUN_SYSCALL);
	DEFINE(RUN_KERNEL_EVENT, KLET_RUN_KERNEL_EVENT);
	return 0;
}
