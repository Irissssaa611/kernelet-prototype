#pragma once

#include "sandbox.h"

#define POC_INITIAL_MIB 4U

struct experiment_opts {
	struct sandbox_opts carriers;
	unsigned int memory_initial_mib;
	unsigned int memory_max_mib;
	const char *cgroup;
	int kernel_log;
	const char *console_path, *log_path;
};

void experiment_start(struct sandbox *sb, int sys_fd, const char *name,
		      unsigned int nr_vcpus, const char *cmdline,
		      const struct experiment_opts *opt);
int experiment_finish(struct sandbox *sb);
