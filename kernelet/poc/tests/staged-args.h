#pragma once

#include <stddef.h>

int sandbox_read_staged(const char *path, char *mode, size_t mode_len,
			unsigned int *nr_vcpus, char *cmdline,
			size_t cmdline_len);
