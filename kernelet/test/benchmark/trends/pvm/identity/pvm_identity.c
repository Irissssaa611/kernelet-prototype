// SPDX-License-Identifier: GPL-2.0-only
#include <linux/init.h>
#include <linux/module.h>
#include <asm/cpufeature.h>

static int __init pvm_identity_init(void)
{
	pr_info("pvm-benchmark: X86_FEATURE_KVM_PVM_GUEST=%d\n",
		!!boot_cpu_has(X86_FEATURE_KVM_PVM_GUEST));
	return 0;
}
module_init(pvm_identity_init);
MODULE_LICENSE("GPL");
