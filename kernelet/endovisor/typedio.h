// SPDX-License-Identifier: GPL-2.0
#ifndef KLET_TYPEDIO_H
#define KLET_TYPEDIO_H

#include <linux/types.h>
#include <typedio_abi_generated.h>

// Endovisor-facing device lifecycle and carrier service API.
struct klet_inst;
struct klet_carrier;
void klet_typedio_carrier_online(struct klet_carrier *carrier);
void klet_typedio_carrier_offline(struct klet_carrier *carrier);
struct klet_device;
int klet_typedio_init(void);
void klet_typedio_exit(void);
long klet_typedio_attach(struct klet_inst *inst,
			 const struct klet_device __user *arg);
void klet_typedio_detach(struct klet_inst *inst);
s64 klet_typedio_service(struct klet_inst *inst, u32 vcpu, u64 op, u64 a0,
			 u64 a1, u64 a2, u64 a3);
int klet_typedio_vsock_init(void);
void klet_typedio_vsock_exit(void);

#endif
