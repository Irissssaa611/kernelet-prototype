# Standalone static userspace tools, suitable for the tiny outer Linux initramfs.
CC ?= gcc
CFLAGS ?= -O2 -Wall -Wextra -Werror
LDFLAGS ?= -static
OUT ?= ../../.build/vsock-tools
TOOLS := klet-vsock-listen klet-vsock-connect klet-vsock-bench vsock_bench vsock-host-bench klet-vsock-test typedio-vsock-guest typedio-vsock-host
.PHONY: all clean help
all: $(addprefix $(OUT)/,$(TOOLS))
help:
	@echo 'make [OUT=directory] [LDFLAGS=-static]: build static Vsock tools and tests'
$(OUT):
	mkdir -p $@
$(OUT)/klet-vsock-listen: klet-vsock-bridge.c klet_vsock.c klet_vsock.h ../uapi/klet_vsock.h | $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ klet-vsock-bridge.c klet_vsock.c
$(OUT)/klet-vsock-connect: klet-vsock-bridge.c klet_vsock.c klet_vsock.h ../uapi/klet_vsock.h | $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) -DKLET_CONNECT -o $@ klet-vsock-bridge.c klet_vsock.c
$(OUT)/klet-vsock-bench: klet-vsock-bench.c vsock-bench-common.h klet_vsock.c klet_vsock.h ../uapi/klet_vsock.h | $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ klet-vsock-bench.c klet_vsock.c
$(OUT)/klet-vsock-test: klet-vsock-test.c klet_vsock.c klet_vsock.h ../uapi/klet_vsock.h | $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ klet-vsock-test.c klet_vsock.c
$(OUT)/vsock_bench: vsock_bench.c vsock-bench-common.h | $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ vsock_bench.c
$(OUT)/vsock-host-bench: vsock-host-bench.c vsock-bench-common.h | $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ vsock-host-bench.c
clean:
	rm -f $(addprefix $(OUT)/,$(TOOLS))

VSOCK_STAGE := $(abspath ../../.build/stage-vsock)
VSOCK_LOG := $(abspath ../../.build/serial-vsock.log)
.PHONY: stage qemu-test
stage: all
	$(MAKE) -C ../.. endovisor-module
	mkdir -p $(VSOCK_STAGE)/modules $(VSOCK_STAGE)/tests
	cp ../endovisor.ko $(VSOCK_STAGE)/modules/
	printf '%s\n' endovisor.ko > $(VSOCK_STAGE)/modules/order
	cp $(OUT)/klet-vsock-test $(VSOCK_STAGE)/tests/10-vsock
qemu-test: stage
	$(MAKE) -C ../.. run STAGE=$(VSOCK_STAGE) SERIAL=$(VSOCK_LOG) \
	  INITRAMFS=$(abspath ../../.build/vsock-host.cpio.gz) \
	  INITRAMFS_LIST=$(abspath ../../.build/vsock-host.list) TIMEOUT=60
	grep -q 'PASS klet-vsock ALL' $(VSOCK_LOG)
	grep -q 'INIT: /tests/10-vsock exited 0' $(VSOCK_LOG)
	grep -q 'kernelet: endovisor unloaded' $(VSOCK_LOG)
	! grep -E 'FAIL klet-vsock|Kernel panic|BUG:|Oops:' $(VSOCK_LOG)

$(OUT)/typedio-vsock-guest: typedio-vsock-test.c | $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ $<
$(OUT)/typedio-vsock-host: typedio-vsock-test.c klet_vsock.c | $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) -DTEST_HOST -o $@ $^

all: $(OUT)/typedio-vsock-bench-guest $(OUT)/typedio-vsock-bench-host
$(OUT)/typedio-vsock-bench-guest: typedio-vsock-bench-run.c | $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) -o $@ $<
$(OUT)/typedio-vsock-bench-host: typedio-vsock-bench-run.c | $(OUT)
	$(CC) $(CFLAGS) $(LDFLAGS) -DTEST_HOST -o $@ $<
