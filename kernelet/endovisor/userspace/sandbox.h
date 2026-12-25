#ifndef KLET_SANDBOX_H
#define KLET_SANDBOX_H

#include <sys/types.h>

#include <endovisor.h>

// Settings applied to each Linux carrier before exec.
struct sandbox_opts {
	int pin; /* -p: the carrier of virtual CPU i on processor i */
	int cpu_lo,
		cpu_hi; /* every carrier on processors [lo, hi]; hi < 0: no mask */
	int seccomp_kill_nr; /* --seccomp-kill: a filter that kills on this call; -1 */
};

// Owns the sandbox FD and every carrier PID recorded after fork.
struct sandbox {
	int fd, slot;
	unsigned int nr_vcpus;
	pid_t pids[KLET_MAX_VCPUS];
	struct klet_exit ex;
};

// Attach a TypedIO device; returns its index or -1 with errno set.
int sandbox_attach_device(const struct sandbox *sb,
			  const struct klet_device *device);
int sandbox_attach_ramdisk(const struct sandbox *sb, unsigned int bytes,
			   int readonly);

void sandbox_opts_init(struct sandbox_opts *opt);

int open_system(void);
int register_kind(int sys_fd, const char *name, const char *image_path);
int find_kind(int sys_fd, const char *name);
void join_cgroup(const char *dir);
void start_carrier(int exec_fd, unsigned int vcpu,
		   const struct sandbox_opts *opt);
// Create a fresh handle. The caller retains the system FD and registered kind.
int sandbox_create(struct sandbox *sb, int system_fd,
		   struct klet_create *create);
// Attach the contents of an archive, then release the temporary archive FD.
int sandbox_set_initramfs(const struct sandbox *sb, const char *path);
// The module takes its own references to supplied output FDs. Pass -1 to skip one.
int sandbox_set_output(const struct sandbox *sb, int console_fd, int log_fd);
void sandbox_reap(struct sandbox *sb);
void sandbox_close(struct sandbox *sb);
void start_carriers(struct sandbox *sb, const struct sandbox_opts *opt);
void wait_sandbox(int sandbox_fd, const pid_t *pids, unsigned int nr_vcpus,
		  struct klet_exit *ex);
/* For the drivers. */
int sandbox_exited(const struct sandbox *sb, int timeout_ms);
void sandbox_print_stats(const struct sandbox *sb, const char *when);
void sandbox_say(const char *fmt, ...) __attribute__((format(printf, 1, 2)));
// Poll until the last endovisor reference drops after closing descriptors,
// and log the outcome via `sandbox_say()`.
int wait_endovisor_released(void);
void msleep(int ms);
long long now_ms(void);

/* The prefix of every line sandbox_say() prints: "holder", "RUN-MEM", ... */
extern const char *sandbox_who;

#endif /* KLET_SANDBOX_H */
