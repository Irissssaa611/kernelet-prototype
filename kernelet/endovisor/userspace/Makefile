# Standalone static userspace tools, suitable for the tiny outer Linux initramfs.
CC ?= gcc
CFLAGS ?= -O2 -Wall -Wextra -Werror
LDFLAGS ?= -static
OUT ?= ../../.build/vsock-tools
TOOLS := klet-vsock-listen klet-vsock-connect klet-vsock-bench vsock_bench vsock-host-bench klet-vsock-test typedio-vsock-guest typedio-vsock-host typedio-vsock-bench-guest typedio-vsock-bench-host
.PHONY: all clean help
all: $(addprefix $(OUT)/,$(TOOLS))
include ../../typedio/abi.mk
CPPFLAGS += -I$(TYPEDIO_INCLUDE)
$(addprefix $(OUT)/,$(TOOLS)): $(TYPEDIO_HEADER)
help:
	@echo 'make [OUT=directory] [LDFLAGS=-static]: build static Vsock tools and tests'
$(OUT):
	mkdir -p $@
$(OUT)/klet-vsock-listen: klet-vsock-bridge.c klet_vsock.c klet_vsock.h ../uapi/klet_vsock.h | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -o $@ klet-vsock-bridge.c klet_vsock.c
$(OUT)/klet-vsock-connect: klet-vsock-bridge.c klet_vsock.c klet_vsock.h ../uapi/klet_vsock.h | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -DKLET_CONNECT -o $@ klet-vsock-bridge.c klet_vsock.c
$(OUT)/klet-vsock-bench: vsock-bench.c vsock-bench-matrix.h klet_vsock.c klet_vsock.h ../uapi/klet_vsock.h | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -DKLET_BENCH -o $@ vsock-bench.c klet_vsock.c
$(OUT)/klet-vsock-test: klet-vsock-test.c klet_vsock.c klet_vsock.h ../uapi/klet_vsock.h | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -o $@ klet-vsock-test.c klet_vsock.c
$(OUT)/vsock_bench: vsock-bench.c vsock-bench-matrix.h | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -o $@ vsock-bench.c
$(OUT)/vsock-host-bench: $(OUT)/vsock_bench
	cp $< $@

$(OUT)/typedio-vsock-guest: typedio-vsock-test.c | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -o $@ $<
$(OUT)/typedio-vsock-host: typedio-vsock-test.c klet_vsock.c klet_vsock.h ../uapi/klet_vsock.h ../../tools/asterinas/launch-asterinas.h | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -DTEST_HOST -o $@ typedio-vsock-test.c klet_vsock.c

$(OUT)/typedio-vsock-bench-guest: typedio-vsock-bench-run.c vsock-bench-matrix.h | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -o $@ $<
$(OUT)/typedio-vsock-bench-host: typedio-vsock-bench-run.c vsock-bench-matrix.h | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -DTEST_HOST -o $@ $<

clean:
	rm -f $(addprefix $(OUT)/,$(TOOLS) $(NATIVE_TESTS))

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


NATIVE_TESTS := test-roundtrip-native test-bridge-native
.PHONY: test-native
test-native: $(addprefix $(OUT)/,$(NATIVE_TESTS))
	$(OUT)/test-roundtrip-native
	$(OUT)/test-bridge-native
$(OUT)/test-roundtrip-native: test-roundtrip-native.c vsock-bench.c vsock-bench-matrix.h | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -o $@ $<
$(OUT)/test-bridge-native: test-bridge-native.c klet-vsock-bridge.c klet_vsock.h ../uapi/klet_vsock.h | $(OUT)
	$(CC) $(CPPFLAGS) $(CFLAGS) $(LDFLAGS) -o $@ $<

$(addprefix $(OUT)/,$(NATIVE_TESTS)): $(TYPEDIO_HEADER)
# UAPI aliases require the generated constants alongside the public headers.
.PHONY: install-uapi
PREFIX ?= /usr/local
install-uapi: $(TYPEDIO_HEADER)
	install -d "$(DESTDIR)$(PREFIX)/include/kernelet"
	install -m 644 ../uapi/endovisor.h ../uapi/klet_vsock.h $(TYPEDIO_HEADER) "$(DESTDIR)$(PREFIX)/include/kernelet/"
