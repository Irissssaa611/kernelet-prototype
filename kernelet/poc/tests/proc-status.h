#pragma once

#include <stddef.h>

void proc_status_field(long pid, const char *key, char *buf, size_t len);
char proc_task_state(long pid);
