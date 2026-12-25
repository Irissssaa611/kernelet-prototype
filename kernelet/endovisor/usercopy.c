// SPDX-License-Identifier: GPL-2.0
// OSTD validates the ranges. Linux opens the SMAP window and fixes up
// faults without looking for a VMA. Only the fixup changes DX, so even a
// non-present read fault (error code zero) is distinct from success.

#include <linux/uaccess.h>

#include "kernelet.h"

#define KLET_FIXUP _ASM_EXTABLE_TYPE(1b, 2b, EX_TYPE_KERNELET_UACCESS)

static_assert(sizeof(struct klet_user_access_op) == 16);
static_assert(sizeof(((struct klet_user_access_op *)0)->kind) == sizeof(u32));
static_assert(offsetof(struct klet_user_access_op, src) == 8);
static_assert(offsetof(struct klet_user_access_op, byte) == 8);
static_assert(offsetof(struct klet_user_access_op, old) == 8);
static_assert(offsetof(struct klet_user_access_op, new_value) == 12);
static_assert(sizeof(struct klet_access_result) == 16);
static_assert(offsetof(struct klet_access_result, value) == 0);
static_assert(offsetof(struct klet_access_result, error_code) == 8);

struct klet_access_result klet_user_access(void *addr, unsigned long len,
					   struct klet_user_access_op op)
{
	unsigned long error = KLET_ACCESS_OK;
	unsigned long value = len;
	u32 observed = 0;

	switch (op.kind) {
	case KLET_ACCESS_COPY:
		pagefault_disable();
		__uaccess_begin_nospec();
		asm volatile("1: rep movsb\n2:\n" KLET_FIXUP
			     : "+D"(addr), "+S"(op.src), "+c"(value),
			       "+d"(error)
			     :
			     : "memory");
		__uaccess_end();
		pagefault_enable();
		break;
	case KLET_ACCESS_SET:
		pagefault_disable();
		__uaccess_begin_nospec();
		asm volatile("1: rep stosb\n2:\n" KLET_FIXUP
			     : "+D"(addr), "+c"(value), "+d"(error)
			     : "a"(op.byte)
			     : "memory");
		__uaccess_end();
		pagefault_enable();
		break;
	case KLET_ACCESS_ATOMIC_LOAD:
		pagefault_disable();
		__uaccess_begin_nospec();
		asm volatile("1: movl %2, %0\n2:\n" KLET_FIXUP
			     : "+a"(observed), "+d"(error)
			     : "m"(*(const u32 *)addr)
			     : "memory");
		__uaccess_end();
		pagefault_enable();
		value = observed;
		break;
	case KLET_ACCESS_ATOMIC_CMPXCHG:
		observed = op.old;
		pagefault_disable();
		__uaccess_begin_nospec();
		asm volatile("1: lock cmpxchgl %3, %2\n2:\n" KLET_FIXUP
			     : "+a"(observed), "+d"(error), "+m"(*(u32 *)addr)
			     : "r"(op.new_value)
			     : "cc", "memory");
		__uaccess_end();
		pagefault_enable();
		value = observed;
		break;
	}
	return (struct klet_access_result){ value, error };
}
