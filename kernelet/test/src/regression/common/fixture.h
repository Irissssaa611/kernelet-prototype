/* SPDX-License-Identifier: MPL-2.0 */

#ifndef FIXTURE_H
#define FIXTURE_H

#include <errno.h>
#include <stdbool.h>
#include <unistd.h>

/* A native run expects its QEMU fixtures to exist. Kernelet devices are optional. */
static inline bool missing_kernelet_fixture(const char *path)
{
	return access(path, F_OK) < 0 && errno == ENOENT;
}

#endif
