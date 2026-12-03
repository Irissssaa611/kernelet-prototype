#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <endovisor.h>

#include "staged-args.h"

/*
 * What the Makefile stages beside a driver, in /tests/10-<name>.arg: the
 * driver's mode on the first line, the number of virtual CPUs on the second,
 * the sandbox's command line on the third. Returns 0, or -1 if the file is
 * missing.
 */
int sandbox_read_staged(const char *path, char *mode, size_t mode_len,
			unsigned int *nr_vcpus, char *cmdline,
			size_t cmdline_len)
{
	char line[KLET_CMDLINE_MAX];
	FILE *f = fopen(path, "re");
	int n = 0;

	snprintf(mode, mode_len, "plain");
	*nr_vcpus = 1;
	snprintf(cmdline, cmdline_len, "%s", "");
	if (!f)
		return -1;
	while (fgets(line, sizeof(line), f)) {
		line[strcspn(line, "\n")] = 0;
		if (n == 0)
			snprintf(mode, mode_len, "%s", line);
		else if (n == 1)
			*nr_vcpus = (unsigned int)atoi(line);
		else if (n == 2)
			snprintf(cmdline, cmdline_len, "%s", line);
		n++;
	}
	fclose(f);
	return 0;
}
