// SPDX-License-Identifier: MPL-2.0
#define _GNU_SOURCE
#include <signal.h>

#include "test.h"

static volatile sig_atomic_t terminated;

static void handle_term(int signal)
{
	terminated = signal == SIGTERM;
}

int main(void)
{
	struct sigaction action = { .sa_handler = handle_term };
	sigset_t blocked, original;
	unsigned char received[sizeof(payload)];

	sigemptyset(&action.sa_mask);
	sigemptyset(&blocked);
	sigaddset(&blocked, SIGTERM);
	require_sys(sigprocmask(SIG_BLOCK, &blocked, &original) == 0,
		    "block TERM");
	require_sys(sigaction(SIGTERM, &action, NULL) == 0,
		    "install TERM handler");
	read_all(0, received, sizeof(received));
	expect_bytes("server stdin", received, payload, sizeof(payload));
	expect_eof(0, "server stdin");
	write_all(1, output, sizeof(output));
	write_all(2, diagnostic, sizeof(diagnostic));
	sigdelset(&original, SIGTERM);
	while (!terminated)
		sigsuspend(&original);
	return 7;
}
