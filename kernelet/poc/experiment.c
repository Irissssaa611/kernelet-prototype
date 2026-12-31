#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <stdio.h>
#include <string.h>
#include <sys/ioctl.h>
#include <unistd.h>

#include "experiment.h"

static void die(const char *what)
{
	perror(what);
	exit(127);
}

/* Open a console or log file for the sandbox, or use one of ours. */
static int out_fd(const char *path, int ours)
{
	int fd;

	if (!path)
		return ours;
	fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
	if (fd < 0)
		die(path);
	return fd;
}

// Create the PoC sandbox and start its carriers before the driver observes it.
void experiment_start(struct sandbox *sb, int sys_fd, const char *name,
		      unsigned int nr_vcpus, const char *cmdline,
		      const struct experiment_opts *opt)
{
	unsigned int initial = opt->memory_initial_mib ?: POC_INITIAL_MIB;
	struct klet_create create = {
		.kind = (__u32)find_kind(sys_fd, name),
		.nr_vcpus = nr_vcpus,
		.memory_initial = (__u64)initial << 20,
		.memory_max = (__u64)(opt->memory_max_mib ?: initial) << 20,
		.max_tasks = 256,
		.cmdline = (__u64)(unsigned long)cmdline,
		.cmdline_len = (__u32)strlen(cmdline),
	};
	struct klet_stats st = { 0 };

	if (opt->cgroup) /* before the create: the group becomes the sandbox's */
		join_cgroup(opt->cgroup);
	if (sandbox_create(sb, sys_fd, &create) < 0)
		die("KLET_CREATE");
	if (!opt->kernel_log) {
		int out = out_fd(opt->console_path, 1),
		    err = out_fd(opt->log_path, 2);

		if (sandbox_set_output(sb, out, err) < 0)
			die("configure console and log");
		if (out != 1)
			close(out); /* the endovisor holds its own reference */
		if (err != 2)
			close(err);
	}
	/* A disk would be attached here: KLET_ATTACH_DEVICE with its open file. */
	if (ioctl(sb->fd, KLET_GET_STATS, &st) < 0)
		die("KLET_GET_STATS");
	sb->slot = (int)st.slot;
	sandbox_say("sandbox %d created: kind %s, %u vcpu(s), cmdline \"%s\"",
		    sb->slot, name, nr_vcpus, cmdline);

	start_carriers(sb, &opt->carriers);
}

int experiment_finish(struct sandbox *sb)
{
	wait_sandbox(sb->fd, sb->pids, sb->nr_vcpus, &sb->ex);
	sandbox_reap(sb);
	sandbox_print_stats(sb, "at its end");
	sandbox_close(sb);

	switch (sb->ex.how) {
	case KLET_END_EXITED:
		sandbox_say(
			"sandbox %d exited: the kernel proper powered off, exit code %d",
			sb->slot, sb->ex.code);
		return sb->ex.code;
	case KLET_END_PANICKED:
		sandbox_say("sandbox %d: the kernelet panicked: %.*s", sb->slot,
			    KLET_MESSAGE_LEN, sb->ex.message);
		return 128;
	default:
		sandbox_say("sandbox %d was killed: reason %#x", sb->slot,
			    sb->ex.reason);
		return 129;
	}
}
