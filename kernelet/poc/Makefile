# Run shared build rules with paths relative to the Kernelet root.
ifeq ($(notdir $(CURDIR)),poc)
.DEFAULT_GOAL := test
.PHONY: $(or $(MAKECMDGOALS),test)
$(or $(MAKECMDGOALS),test):
	$(MAKE) -C .. -f poc/Makefile $@
else
.DEFAULT_GOAL := test
POC_BUILD := 1
SUITE_MAKE = $(MAKE) -f poc/Makefile
KLET_KERNEL ?= hello
ifeq ($(KLET_KERNEL),hello)
KERNEL_PROPER_DEP := $(CURDIR)/poc/kernels/hello/hello
else ifeq ($(KLET_KERNEL),probe)
KERNEL_PROPER_DEP := $(CURDIR)/poc/kernels/probe/probe
else ifeq ($(KLET_KERNEL),yieldk)
KERNEL_PROPER_DEP := $(CURDIR)/poc/kernels/yield/yield
else ifeq ($(KLET_KERNEL),schedk)
KERNEL_PROPER_DEP := $(CURDIR)/poc/kernels/sched/sched
else ifeq ($(KLET_KERNEL),mem)
KERNEL_PROPER_DEP := $(CURDIR)/poc/kernels/mem/mem
else ifeq ($(filter $(KLET_KERNEL),piecheck paniccheck),)
$(error unknown PoC kernel $(KLET_KERNEL))
endif
TESTS := hello pie probe yield sched-policy sched-coop sched-fpu \
         mem-func mem-r2 mem-conc mem-kill mem-pressure panic-test

STAGE = $(BUILD)/stage-poc
INIT = $(BUILD)/poc-init
INITRAMFS = $(BUILD)/poc.cpio.gz
INITRAMFS_LIST = $(BUILD)/poc.list
include Makefile
HELLO_ELF  := $(CURDIR)/poc/kernels/hello/hello
PROBE_ELF  := $(CURDIR)/poc/kernels/probe/probe
YIELD_ELF  := $(CURDIR)/poc/kernels/yield/yield
SCHED_ELF  := $(CURDIR)/poc/kernels/sched/sched
HOLDER     := $(BUILD)/holder
RUNTEST    := $(BUILD)/run-test
.PHONY: stage-hello stage-probe stage-yield hello probe yield
.PHONY: check-log check-probe-log check-probe-seccomp check-probe-klet-kill check-yield-log
BENCHES := sched-fair sched-perf mem-perf
BENCH_OUT := $(BUILD)/bench
# The measurements. Each one's boots go to .build/bench/<name>.out, and its
# check, run once, to .build/bench/<name>.table, which is what is printed. The
# check's verdict is reported and never fails `make bench`: BOOTS_ONLY makes
# the bench target leave its check out, and REPORT_ONLY makes the check print
# its verdict and exit 0, so that make adds no error line of its own.
bench:
	@mkdir -p $(BENCH_OUT)
	@for t in $(BENCHES); do \
	  echo "=== make $$t"; \
	  $(SUITE_MAKE) --no-print-directory $$t BOOTS_ONLY=1 > $(BENCH_OUT)/$$t.out 2>&1 || \
	    echo "  BAD     a boot of $$t failed; see $(BENCH_OUT)/$$t.out"; \
	  $(SUITE_MAKE) --no-print-directory check-$$t REPORT_ONLY=1 > $(BENCH_OUT)/$$t.table 2>&1; \
	  cat $(BENCH_OUT)/$$t.table; \
	done; \
	echo "make bench: done; the tables are in $(BENCH_OUT)/*.table"

# Clippy needs the same embedded tenant programs and target as an image build.
clippy: $(CRATES_STAMP) $(HELLO_ELF) $(PROBE_ELF) $(YIELD_ELF) $(SCHED_ELF) $(CURDIR)/poc/kernels/mem/mem
	CARGO_TARGET_DIR=$(CARGO_DIR) RUSTFLAGS="$(KLET_RUSTFLAGS)" \
	OSTD_TASK_STACK_SIZE_IN_PAGES=$(KLET_STACK_PAGES) $(CARGO) clippy \
	    --locked --offline --release --target $(RUST_TARGET) $(KLET_BUILD_STD) \
	    --no-deps --workspace -- -D warnings

# The tenant program, assembled exactly as the book says. It has to sit next to
# the kernel proper because `include_bytes!("../hello")` says so.
$(HELLO_ELF): $(CURDIR)/poc/kernels/hello/hello.S
	gcc -static -nostdlib $< -o $@

$(PROBE_ELF): $(CURDIR)/poc/kernels/probe/probe.S
	gcc -static -nostdlib $< -o $@

$(YIELD_ELF): $(CURDIR)/poc/kernels/yield/yield.S
	gcc -static -nostdlib $< -o $@

$(SCHED_ELF): $(CURDIR)/poc/kernels/sched/sched.S
	gcc -static -nostdlib $< -o $@

$(CURDIR)/poc/kernels/mem/mem: $(CURDIR)/poc/kernels/mem/mem.S
	gcc -static -nostdlib $< -o $@

.PHONY: bench runtime
runtime: $(HOLDER) $(RUNTEST) $(addprefix $(BUILD)/,uapi-check run-pie yield-rival run-sched run-mem)

EXPERIMENT_DEPS := $(SANDBOX_DEPS) poc/experiment.c poc/experiment.h \
                   poc/tests/proc-status.c poc/tests/proc-status.h

$(BUILD)/holder: poc/holder.c $(EXPERIMENT_DEPS)
	@mkdir -p $(BUILD)
	$(RT_CC) -I poc -I poc/tests -o $@ $(filter %.c,$^)

$(BUILD)/run-test: poc/run-test.c
	@mkdir -p $(BUILD)
	$(RT_CC) -o $@ $(filter %.c,$^)

$(BUILD)/yield-rival: poc/tests/yield/yield-rival.c
	@mkdir -p $(BUILD)
	$(RT_CC) -o $@ $(filter %.c,$^)

$(BUILD)/uapi-check: poc/tests/hello/uapi-check.c $(SANDBOX_DEPS) poc/tests/proc-status.c poc/tests/proc-status.h
	@mkdir -p $(BUILD)
	$(RT_CC) -I poc -I poc/tests -o $@ $(filter %.c,$^)

$(BUILD)/run-pie: poc/tests/pie/run-pie.c $(SANDBOX_DEPS)
	@mkdir -p $(BUILD)
	$(RT_CC) -o $@ $(filter %.c,$^)

$(BUILD)/run-sched: poc/tests/sched/run-sched.c $(EXPERIMENT_DEPS) poc/tests/staged-args.c poc/tests/staged-args.h
	@mkdir -p $(BUILD)
	$(RT_CC) -I poc -I poc/tests -o $@ $(filter %.c,$^) -pthread

$(BUILD)/run-mem: poc/tests/mem/run-mem.c $(EXPERIMENT_DEPS) poc/tests/staged-args.c poc/tests/staged-args.h
	@mkdir -p $(BUILD)
	$(RT_CC) -I poc -I poc/tests -o $@ $(filter %.c,$^)

# --- staging the guest ----------------------------------------------

# Every boot stages the one endovisor.ko, with the module parameters of its
# test, the image of its kernel proper as /<kernel>.image, the holder, and the
# test itself as /tests/10-<name>. A test that is a sequence of holder
# invocations is run-test, which reads its steps from /tests/10-<name>.cmd.
# The sandbox's control group is /sys/fs/cgroup/sandbox (made by the holder's
# -c): the endovisor refuses one in the root group.
SANDBOX_CG := /sys/fs/cgroup/sandbox

# $(call stage_base,<module parameters>)
define stage_base
	mkdir -p $(STAGE)/modules $(STAGE)/tests
	rm -f $(STAGE)/tests/* $(STAGE)/*.klet $(STAGE)/*.image $(STAGE)/*.console $(STAGE)/*.log
	rm -f $(addprefix $(STAGE)/,holder yield-rival uapi-check run-pie run-sched run-mem)
	cp $(ENDOVISOR_KO) $(STAGE)/modules/
	printf 'endovisor.ko $(1)\n' > $(STAGE)/modules/order
	cp $(IMAGE) $(STAGE)/$(KLET_KERNEL).image
	cp $(HOLDER) $(STAGE)/holder
endef

# $(call stage_cmd,<test>): run-test as /tests/10-<test>; the caller writes the .cmd.
define stage_cmd
	cp $(RUNTEST) $(STAGE)/tests/10-$(1)
	chmod +x $(STAGE)/tests/10-$(1)
endef

# The hello boot runs uapi-check, the endovisor UAPI's errors, first; then the
# 100-line kernel with its console and log in files, which are shown after it.
stage-hello: endovisor-module image $(HOLDER) $(BUILD)/uapi-check $(RUNTEST)
	$(call stage_base,)
	cp $(BUILD)/uapi-check $(STAGE)/uapi-check
	$(call stage_cmd,hello)
	printf '%s\n' \
	  'run /uapi-check /hello.image' \
	  'run /holder register hello /hello.image' \
	  'run /holder run -c $(SANDBOX_CG) --console /hello.console --log /hello.log hello 1' \
	  'show /hello.console' \
	  'show /hello.log' > $(STAGE)/tests/10-hello.cmd
	@echo "staged: endovisor.ko, /hello.image, /tests/10-hello"

# One registered PIE kind runs several overlapping instances with private state.
.PHONY: stage-pie pie
stage-pie: endovisor-module image $(HOLDER) $(BUILD)/run-pie $(RUNTEST)
	$(call stage_base,)
	cp $(BUILD)/run-pie $(STAGE)/run-pie
	$(call stage_cmd,pie)
	printf '%s\n' 'run /run-pie /piecheck.image' > $(STAGE)/tests/10-pie.cmd
	@echo "staged: endovisor.ko, /piecheck.image, /tests/10-pie"

# The same task code must work with either strategy; the host verifies that
# abort really stops the sandbox and that unwind runs its cleanup paths.
.PHONY: stage-panic panic-test panic-test-one
stage-panic: endovisor-module image $(HOLDER) $(RUNTEST)
	$(call stage_base,)
	$(call stage_cmd,panic)
	printf '%s\n' \
	  'run /holder register panic /paniccheck.image' \
	  'run /holder run -k -c $(SANDBOX_CG) panic 1 catch' \
	  'run /holder run -k -c $(SANDBOX_CG) panic 1 abort' > $(STAGE)/tests/10-panic.cmd

panic-test:
	$(SUITE_MAKE) panic-test-one KLET_PANIC=abort
	$(SUITE_MAKE) panic-test-one KLET_PANIC=unwind

panic-test-one:
	$(SUITE_MAKE) KLET_KERNEL=paniccheck linux stage-panic initramfs
	$(SUITE_MAKE) run SERIAL=$(BUILD)/serial-panic-$(KLET_PANIC).log TIMEOUT=$(call boot_timeout,60)
	python3 poc/tests/panic/check-panic-log.py $(BUILD)/serial-panic-$(KLET_PANIC).log $(KLET_PANIC)

# WATCH=0 loads the module with the per-processor watch timer turned off, which
# is the control for the yield test. The carrier of the sandbox's one virtual
# CPU is pinned to CPU 0 (-p), with the competitor; the prodder and run-test
# itself are on CPU 1.
WATCH ?= 1
stage-yield: endovisor-module image $(HOLDER) $(BUILD)/yield-rival $(RUNTEST)
	$(call stage_base,klet_watch=$(WATCH))
	cp $(BUILD)/yield-rival $(STAGE)/yield-rival
	$(call stage_cmd,yield)
	printf '%s\n' \
	  'pin 1' \
	  'run /holder register yieldk /yieldk.image' \
	  'start prodder /yield-rival prodder' \
	  'start rival /yield-rival competitor' \
	  'sleep 300' \
	  'run /holder run -k -p -c $(SANDBOX_CG) yieldk 1' \
	  'wait rival' \
	  'kill prodder' > $(STAGE)/tests/10-yield.cmd
	@echo "staged: endovisor.ko (klet_watch=$(WATCH)), /yieldk.image, /tests/10-yield"

# PROBE_RUNMODE says how the probe's sandbox ends: `kill`, a SIGKILL to the
# carrier of vCPU 0 a second after the start, which the watch timer finds in
# kernelet code and evicts; `seccomp`, a filter that kills the process on the
# probe's endless system call; `klet-kill`, KLET_KILL a second after the start,
# which leaves the spinning carrier to the eviction sweep.
PROBE_RUNMODE ?= kill
PROBE_HOW_kill      := --kill-after 1000
PROBE_HOW_seccomp   := --seccomp-kill 1000
PROBE_HOW_klet-kill := --klet-kill-after 1000
stage-probe: endovisor-module image $(HOLDER) $(RUNTEST)
	$(call stage_base,)
	$(call stage_cmd,probe)
	printf '%s\n' \
	  'run /holder register probe /probe.image' \
	  'run /holder run -k -c $(SANDBOX_CG) $(PROBE_HOW_$(PROBE_RUNMODE)) probe 1' > $(STAGE)/tests/10-probe.cmd
	@echo "staged: endovisor.ko, /probe.image, /tests/10-probe ($(PROBE_RUNMODE))"

# --- the scheduler experiments ------------------------------------------

# The driver, run-sched, reads three lines from /tests/10-sched.arg: what it
# does around the sandbox, how many virtual CPUs the sandbox has, and the
# command line the kernel proper reads through
# ostd::boot::boot_info().kernel_cmdline.
SCHED_VCPUS   ?= 2
SCHED_MODE    ?= policy
SCHED_DUR     ?= 3000
SCHED_ARGS    ?=
SCHED_RUNMODE ?= policy
MIRROR        ?= 1

stage-sched: endovisor-module image $(HOLDER) $(BUILD)/run-sched
	$(call stage_base,klet_watch=$(WATCH) klet_mirror=$(MIRROR))
	cp $(BUILD)/run-sched $(STAGE)/tests/10-sched
	chmod +x $(STAGE)/tests/10-sched
	printf '%s\n%s\n%s\n' '$(SCHED_RUNMODE)' '$(SCHED_VCPUS)' \
	  'mode=$(SCHED_MODE) dur=$(SCHED_DUR) $(SCHED_ARGS)' > $(STAGE)/tests/10-sched.arg
	@echo "staged: endovisor.ko, /schedk.image, /tests/10-sched $(SCHED_RUNMODE), mode=$(SCHED_MODE)"

# One boot of the sched kernel. Everything about it comes from the variables above.
.PHONY: sched-boot
sched-boot:
	$(SUITE_MAKE) KLET_KERNEL=schedk linux
	$(SUITE_MAKE) KLET_KERNEL=schedk stage-sched initramfs
	$(SUITE_MAKE) run TIMEOUT=$(call boot_timeout,$(SCHED_TIMEOUT))

SCHED_TIMEOUT ?= 180

SCHED_POLICY_LOG := $(BUILD)/serial-sched-policy.log
SCHED_COOP_ON    := $(BUILD)/serial-sched-coop-on.log
SCHED_COOP_OFF   := $(BUILD)/serial-sched-coop-off.log
SCHED_COOP_OVER  := $(BUILD)/serial-sched-coop-over.log
SCHED_FAIR1      := $(BUILD)/serial-sched-fair1.log
SCHED_FAIR50     := $(BUILD)/serial-sched-fair50.log
SCHED_FAIR50O    := $(BUILD)/serial-sched-fair50o.log
SCHED_PERF_LOG   := $(BUILD)/serial-sched-perf-

.PHONY: sched-policy sched-coop sched-fair sched-perf sched-fpu sched
# The sched tests; sched-fair and sched-perf are measurements, run by `bench`.
sched: sched-policy sched-coop sched-fpu

# 1. The policy is obeyed, and it preempts.
sched-policy:
	$(SUITE_MAKE) sched-boot SCHED_MODE=policy SCHED_RUNMODE=policy SCHED_DUR=3000 SCHED_TIMEOUT=120
	cp $(SERIAL) $(SCHED_POLICY_LOG)
	@$(SUITE_MAKE) --no-print-directory check-sched-policy

# 5. The floating-point state of two tenant threads survives the switch.
sched-fpu:
	$(SUITE_MAKE) sched-boot SCHED_MODE=fpu SCHED_RUNMODE=policy SCHED_DUR=3000 SCHED_TIMEOUT=120
	cp $(SERIAL) $(BUILD)/serial-sched-fpu.log
	@$(SUITE_MAKE) --no-print-directory check-sched-fpu

# 2. Cooperative: the mirror, with it and without it, and the overstayer.
#
# The design bounds a critical section that Linux wants the processor back
# from at two 1 ms ticks (watch.c forces the yield at the first tick at least a
# millisecond after the first strike). The check allows 4000 us, because the
# deferral is measured in wall clock, and a tick that a busy host delivers late
# lengthens it; the check prints beside it the boot's stolen_ms and the longest
# gap between two watch ticks.
sched-coop:
	$(SUITE_MAKE) sched-boot SCHED_MODE=coop SCHED_RUNMODE=coop SCHED_DUR=10000 SCHED_TIMEOUT=180 MIRROR=1
	cp $(SERIAL) $(SCHED_COOP_ON)
	$(SUITE_MAKE) sched-boot SCHED_MODE=coop SCHED_RUNMODE=coop SCHED_DUR=10000 SCHED_TIMEOUT=180 MIRROR=0
	cp $(SERIAL) $(SCHED_COOP_OFF)
	$(SUITE_MAKE) sched-boot SCHED_MODE=coop-over SCHED_RUNMODE=coop SCHED_DUR=10000 SCHED_TIMEOUT=180 MIRROR=1
	cp $(SERIAL) $(SCHED_COOP_OVER)
	@$(SUITE_MAKE) --no-print-directory check-sched-coop

# 3. Fair: the sandbox's share of the processors, with 1, 50 and 50+overstayer.
sched-fair:
	rm -f $(SCHED_FAIR1) $(SCHED_FAIR50) $(SCHED_FAIR50O)
	$(SUITE_MAKE) sched-boot SCHED_MODE=fair SCHED_ARGS="tasks=1" SCHED_RUNMODE=fair SCHED_DUR=10000 SCHED_TIMEOUT=180
	cp $(SERIAL) $(SCHED_FAIR1)
	$(SUITE_MAKE) sched-boot SCHED_MODE=fair SCHED_ARGS="tasks=50" SCHED_RUNMODE=fair SCHED_DUR=10000 SCHED_TIMEOUT=180
	cp $(SERIAL) $(SCHED_FAIR50)
	$(SUITE_MAKE) sched-boot SCHED_MODE=fair SCHED_ARGS="tasks=50 over=1" SCHED_RUNMODE=fair SCHED_DUR=10000 SCHED_TIMEOUT=180
	cp $(SERIAL) $(SCHED_FAIR50O)
	@test -n "$(BOOTS_ONLY)" || $(SUITE_MAKE) --no-print-directory check-sched-fair

# 4. Efficient: five runs, kernelet and native Linux side by side.
sched-perf:
	rm -f $(SCHED_PERF_LOG)*.log
	for i in 1 2 3 4 5; do \
	  $(SUITE_MAKE) sched-boot SCHED_MODE=perf SCHED_RUNMODE=perf SCHED_DUR=8000 SCHED_TIMEOUT=180 && \
	  cp $(SERIAL) $(SCHED_PERF_LOG)$$i.log || exit 1; \
	done
	@test -n "$(BOOTS_ONLY)" || $(SUITE_MAKE) --no-print-directory check-sched-perf

check-sched-policy:
	@rc=0; \
	sed -n '/INIT: loading endovisor.ko/,$$p' $(SCHED_POLICY_LOG) | sed 's/\r$$//' \
	  | grep -E 'SCHED-CONF|SCHED-PHASE|SCHED-TASK|SCHED-TRACE begin|SCHED-RESULT|SCHED-ELAPSED|STATS|vCPU' ; \
	python3 poc/tests/sched/sched-model.py $(SCHED_POLICY_LOG) || rc=1; \
	for pat in 'SCHED-DONE' 'kernelet: stopped, exit code 0'; do \
	  if grep -qF "$$pat" $(SCHED_POLICY_LOG); then echo "  ok      $$pat"; \
	  else echo "  MISSING $$pat"; rc=1; fi; \
	done; \
	for pat in $(CHECK_BAD); do \
	  if grep -qF "$$pat" $(SCHED_POLICY_LOG); then \
	    echo "  BAD     the log contains $$pat"; rc=1; \
	  else echo "  ok      no $$pat"; fi; \
	done; \
	$(call CHECK_UNLOAD,$(SCHED_POLICY_LOG)); \
	if [ $$rc -eq 0 ]; then echo "make sched-policy: PASS"; else echo "make sched-policy: FAIL"; fi; \
	exit $$rc

check-sched-fpu:
	@rc=0; \
	grep -E 'SCHED-RESULT fpu|SCHED-FPU|fpu_swap' $(SERIAL) | sed 's/\r$$//'; \
	if grep -q 'SCHED-RESULT fpu OK' $(SERIAL); then \
	  echo "  ok      two tenant threads kept four distinct xmm values each across every switch"; \
	else echo "  BAD     the floating-point state did not survive the switch"; rc=1; fi; \
	n=$$(grep -o 'checkins=[0-9]*' $(SERIAL) | tail -1 | cut -d= -f2); \
	if [ "$${n:-0}" -ge 100 ]; then echo "  ok      $$n check-in(s)"; \
	else echo "  BAD     only $${n:-0} check-in(s): the test did not really run"; rc=1; fi; \
	for pat in $(CHECK_BAD); do \
	  if grep -qF "$$pat" $(SERIAL); then echo "  BAD     the log contains $$pat"; rc=1; fi; \
	done; \
	$(call CHECK_UNLOAD,$(SERIAL)); \
	if [ $$rc -eq 0 ]; then echo "make sched-fpu: PASS"; else echo "make sched-fpu: FAIL"; fi; \
	exit $$rc

check-sched-coop:
	@rc=0; \
	for f in $(SCHED_COOP_ON) $(SCHED_COOP_OFF) $(SCHED_COOP_OVER); do \
	  echo "--- $$f"; grep -E 'STATS|SCHED-RESULT coop|competitor rounds|SIB-USEC|KLET-USEC|runnable task' $$f | sed 's/\r$$//'; \
	done; \
	bon=$$(grep -o 'bad_preempt=[0-9]*' $(SCHED_COOP_ON) | tail -1 | cut -d= -f2); \
	boff=$$(grep -o 'bad_preempt=[0-9]*' $(SCHED_COOP_OFF) | tail -1 | cut -d= -f2); \
	bovr=$$(grep -o 'bad_preempt=[0-9]*' $(SCHED_COOP_OVER) | tail -1 | cut -d= -f2); \
	fy=$$(grep -o 'forced_yields=[0-9]*' $(SCHED_COOP_OVER) | tail -1 | cut -d= -f2); \
	dus=$$(grep -o 'longest_defer_us=[0-9]*' $(SCHED_COOP_OVER) | tail -1 | cut -d= -f2); \
	stolen=$$(grep -o 'stolen_ms=[0-9]*' $(SCHED_COOP_OVER) | tail -1 | cut -d= -f2); \
	gap=$$(grep -o 'longest_tick_gap_us=[0-9]*' $(SCHED_COOP_OVER) | tail -1 | cut -d= -f2); \
	if [ "$${bon:-1}" -eq 0 ]; then \
	  echo "  ok      with the mirror on, 0 involuntary deschedules of a carrier in a critical section"; \
	else echo "  BAD     with the mirror on, $$bon involuntary deschedule(s) in a critical section"; rc=1; fi; \
	echo "  info    with the mirror off: $$boff involuntary deschedule(s) in a critical section"; \
	if [ "$${boff:-0}" -gt 0 ]; then \
	  echo "  ok      the mirror is what makes the difference (off: $$boff, on: $$bon)"; \
	else echo "  info    the control run also saw 0; the host did not preempt a critical section"; fi; \
	if [ "$${fy:-0}" -gt 0 ]; then \
	  echo "  ok      the overstayer was forced to yield $$fy time(s)"; \
	else echo "  BAD     the overstayer was never forced to yield"; rc=1; fi; \
	echo "  info    the overstayer boot's longest deferral was $$dus us, measured in wall clock;" \
	     "its carriers spent $${stolen:-?} ms off a processor while running kernelet code (stolen_ms)," \
	     "and the longest gap between two watch ticks was $${gap:-?} us"; \
	if [ "$${dus:-999999}" -le 4000 ]; then \
	  echo "  ok      no critical section kept a processor for more than 4000 us (longest deferral $$dus us)"; \
	else echo "  BAD     a critical section kept a processor for $$dus us"; rc=1; fi; \
	if [ "$${bovr:-1}" -eq 0 ]; then \
	  echo "  ok      even with an overstayer, 0 involuntary deschedules in a critical section"; \
	else echo "  BAD     with an overstayer, $$bovr involuntary deschedule(s)"; rc=1; fi; \
	for f in $(SCHED_COOP_ON) $(SCHED_COOP_OFF) $(SCHED_COOP_OVER); do \
	  for pat in $(CHECK_BAD); do \
	    if grep -qF "$$pat" $$f; then echo "  BAD     $$f contains $$pat"; rc=1; fi; \
	  done; \
	  $(call CHECK_UNLOAD,$$f); \
	done; \
	if [ $$rc -eq 0 ]; then echo "make sched-coop: PASS"; else echo "make sched-coop: FAIL"; fi; \
	exit $$rc

check-sched-fair:
	@rc=0; \
	for f in $(SCHED_FAIR1) $(SCHED_FAIR50) $(SCHED_FAIR50O); do \
	  echo "--- $$(basename $$f)"; grep -E 'SIB-USEC|KLET-USEC|competitor rounds|runnable task|STATS|SCHED-RESULT fair' $$f | sed 's/\r$$//'; \
	done; \
	s1=$$(grep -o 'SIB-USEC [0-9]*' $(SCHED_FAIR1) | tail -1 | awk '{print $$2}'); \
	s2=$$(grep -o 'SIB-USEC [0-9]*' $(SCHED_FAIR50) | tail -1 | awk '{print $$2}'); \
	s3=$$(grep -o 'SIB-USEC [0-9]*' $(SCHED_FAIR50O) | tail -1 | awk '{print $$2}'); \
	e1=$$(grep -o 'elapsed_ms [0-9]*' $(SCHED_FAIR1) | tail -1 | awk '{print $$2}'); \
	e2=$$(grep -o 'elapsed_ms [0-9]*' $(SCHED_FAIR50) | tail -1 | awk '{print $$2}'); \
	e3=$$(grep -o 'elapsed_ms [0-9]*' $(SCHED_FAIR50O) | tail -1 | awk '{print $$2}'); \
	echo "  info    the sibling group got $$s1, $$s2 and $$s3 microseconds of processor over $$e1, $$e2 and $$e3 ms"; \
	echo "  info    the runs are not the same length: strict priority means the lower levels"; \
	echo "          only notice the deadline once the higher ones have gone, so the share -"; \
	echo "          processor microseconds per millisecond of wall clock - is what may be compared"; \
	spread=$$(awk -v a=$$s1 -v b=$$s2 -v c=$$s3 -v x=$$e1 -v y=$$e2 -v z=$$e3 'BEGIN{ \
	  ra=a/x/1000; rb=b/y/1000; rc=c/z/1000; \
	  lo=ra; hi=ra; if(rb<lo)lo=rb; if(rb>hi)hi=rb; if(rc<lo)lo=rc; if(rc>hi)hi=rc; \
	  printf "%.2f %.3f %.3f %.3f", 100.0*(hi-lo)/hi, ra, rb, rc }'); \
	set -- $$spread; \
	echo "  info    the sibling's share was $$2, $$3 and $$4 processors; spread $$1%"; \
	if awk -v s=$$1 'BEGIN{exit !(s<=3.0)}'; then \
	  echo "  ok      the sibling's share is the same whether the sandbox runs 1, 50 or 50 tasks and an overstayer (within 3%)"; \
	else echo "  BAD     the sibling's share varies by $$1%"; rc=1; fi; \
	if awk -v s=$$2 'BEGIN{exit !(s>=0.90 && s<=1.10)}'; then \
	  echo "  ok      and it is close to the ideal of one of the two shared processors"; \
	else echo "  BAD     the sibling's share is $$2 processors, not close to 1"; rc=1; fi; \
	for f in $(SCHED_FAIR1) $(SCHED_FAIR50) $(SCHED_FAIR50O); do \
	  n=$$(grep -o 'at most [0-9]* runnable' $$f | tail -1 | awk '{print $$3}'); \
	  if [ "$${n:-99}" -le 3 ]; then \
	    echo "  ok      $$(basename $$f): the host never saw more than $$n runnable task(s) of the sandbox"; \
	  else echo "  BAD     $$(basename $$f): the host saw $$n runnable tasks of the sandbox"; rc=1; fi; \
	  $(call CHECK_UNLOAD,$$f); \
	  for pat in $(CHECK_BAD); do \
	    if grep -qF "$$pat" $$f; then echo "  BAD     $$(basename $$f) contains $$pat"; rc=1; fi; \
	  done; \
	done; \
	if [ $$rc -eq 0 ]; then echo "make sched-fair: PASS"; else echo "make sched-fair: FAIL"; fi; \
	test -z "$(REPORT_ONLY)" || exit 0; exit $$rc

check-sched-perf:
	@rc=0; \
	python3 poc/tests/sched/sched-perf.py $(SCHED_PERF_LOG)*.log || rc=1; \
	for f in $(SCHED_PERF_LOG)*.log; do \
	  for pat in $(CHECK_BAD); do \
	    if grep -qF "$$pat" $$f; then echo "  BAD     $$f contains $$pat"; rc=1; fi; \
	  done; \
	  $(call CHECK_UNLOAD,$$f); \
	done; \
	if [ $$rc -eq 0 ]; then echo "make sched-perf: PASS"; else echo "make sched-perf: FAIL"; fi; \
	test -z "$(REPORT_ONLY)" || exit 0; exit $$rc

# --- tenant memory: the mem kernel ---------------------------------------

# One boot of the mem kernel. MEM_ARGS is the sandbox's command line (mode=...),
# MEM_MODPARAMS the endovisor's module parameters, MEM_RUNMODE what run-mem
# does around the sandbox (plain, pressure for E7, kill for E11).
MEM_VCPUS     ?= 1
MEM_ARGS      ?= mode=func
MEM_MODPARAMS ?=
MEM_RUNMODE   ?= plain
MEM_TIMEOUT   ?= 180
MEM_LOGDIR    := $(BUILD)/mem
# The target whose verdict check-mem-log prints.
MEM_TARGET    ?= mem-$(MEM_LOG)
SWAP_IMG      := $(MEM_LOGDIR)/swap.img

.PHONY: stage-mem mem-boot mem mem-func mem-r2 mem-conc mem-kill mem-pressure mem-perf
.PHONY: check-mem-log check-mem-r2 check-mem-perf check-mem-kill check-mem-kill-quiet

stage-mem: endovisor-module image $(HOLDER) $(BUILD)/run-mem
	$(call stage_base,$(MEM_MODPARAMS))
	cp $(BUILD)/run-mem $(STAGE)/tests/10-mem
	chmod +x $(STAGE)/tests/10-mem
	printf '%s\n%s\n%s\n' '$(MEM_RUNMODE)' '$(MEM_VCPUS)' '$(MEM_ARGS)' > $(STAGE)/tests/10-mem.arg
	@echo "staged: endovisor.ko $(MEM_MODPARAMS), /mem.image $(MEM_ARGS)"

# MEM_LOG names the copy of the serial log this boot leaves in .build/mem.
mem-boot:
	mkdir -p $(MEM_LOGDIR)
	$(SUITE_MAKE) KLET_KERNEL=mem linux
	$(SUITE_MAKE) KLET_KERNEL=mem stage-mem initramfs
	$(SUITE_MAKE) run TIMEOUT=$(call boot_timeout,$(MEM_TIMEOUT))
	cp $(SERIAL) $(MEM_LOGDIR)/$(MEM_LOG).log

# Everything a passing mem boot's log must and must not contain.
check-mem-log:
	@f=$(MEM_LOGDIR)/$(MEM_LOG).log; rc=0; \
	sed 's/\r$$//' $$f | grep -E 'MEM-|E7-|RUN-MEM: HOG|RUN-MEM: (swap|whole)|MEMSTATS|kernelet: stopped' ; \
	if grep -q 'MEM-CHECK FAIL' $$f; then echo "  BAD     a check failed"; rc=1; fi; \
	n=$$(grep -c 'MEM-CHECK ok' $$f); echo "  info    $$n check(s) passed"; \
	for pat in 'MEM-DONE ok' 'kernelet: stopped, exit code 0' 'INIT: done'; do \
	  if grep -qF "$$pat" $$f; then echo "  ok      $$pat"; else echo "  MISSING $$pat"; rc=1; fi; \
	done; \
	$(call CHECK_UNLOAD,$$f); \
	for pat in $(CHECK_BAD); do \
	  if grep -qF "$$pat" $$f; then echo "  BAD     the log contains $$pat"; grep -nF "$$pat" $$f | head -3; rc=1; \
	  else echo "  ok      no $$pat"; fi; \
	done; \
	if [ $$rc -eq 0 ]; then echo "make $(MEM_TARGET): PASS"; else echo "make $(MEM_TARGET): FAIL"; fi; exit $$rc

# E2, E3, E4 and E10: mapped pages need no Linux fault, one fault maps a
# fault-around window, a protection change keeps the entries, a map under a
# preemption guard is legal, and PROT_NONE goes through the withheld set.
mem-func:
	$(SUITE_MAKE) mem-boot MEM_ARGS="mode=func" MEM_LOG=func
	@$(SUITE_MAKE) --no-print-directory check-mem-log MEM_LOG=func

# E5: Linux sleeps during vm_map while the guest task retains its spin lock.
mem-r2:
	$(SUITE_MAKE) mem-boot MEM_ARGS="mode=r2" MEM_LOG=r2 MEM_MODPARAMS="klet_test_hooks=1 klet_test_sleep_ms=20"
	@$(SUITE_MAKE) --no-print-directory check-mem-r2

check-mem-r2:
	@grep -qF 'MEM-CHECK ok E5: host sleep while holding a guest spin lock' $(MEM_LOGDIR)/r2.log
	@$(SUITE_MAKE) --no-print-directory check-mem-log MEM_LOG=r2

# E8 and E11 on two virtual CPUs: lockless copies against concurrent unmaps,
# a contended cursor whose holder sleeps in vm_map (the test hook), and a
# process that exits under a copy into its memory.
mem-conc:
	$(SUITE_MAKE) mem-boot MEM_VCPUS=2 MEM_ARGS="mode=conc dur=3000" \
	  MEM_MODPARAMS="klet_test_hooks=1" MEM_LOG=conc
	@$(SUITE_MAKE) --no-print-directory check-mem-log MEM_LOG=conc

# E11's second half, and the carriers as Linux tasks: vCPU 1's carrier of a
# two-thread process is preempted (a competitor on its processor), sent
# SIGTERM and SIGUSR1 (ignored: it must live), stopped and continued, and
# killed, while vCPU 0's tenant thread faults in the same address space. The
# kill must end the whole sandbox cleanly. All the while vCPU 1's tenant runs
# the rewind check: its register count and its memory count must never part.
#
# Then two short boots in which vCPU 1's carrier is killed where Linux would
# not act on the SIGKILL by itself, because it is not going to user mode:
# asleep in vcpu_idle with nothing to run (the service path notices), and
# running a kernel task that loops in kernelet code and calls no service (the
# watch timer notices). Each kill must end the sandbox at once, which vCPU 0's
# tenant would otherwise outlive by seconds.
mem-kill:
	$(SUITE_MAKE) mem-boot MEM_VCPUS=2 MEM_ARGS="mode=kill dur=20000" MEM_RUNMODE=kill MEM_LOG=kill
	$(SUITE_MAKE) mem-boot MEM_VCPUS=2 MEM_ARGS="mode=killidle dur=10000" MEM_RUNMODE=killidle MEM_LOG=kill-idle
	$(SUITE_MAKE) mem-boot MEM_VCPUS=2 MEM_ARGS="mode=killspin dur=10000" MEM_RUNMODE=killspin MEM_LOG=kill-spin
	@rc=0; \
	$(SUITE_MAKE) --no-print-directory check-mem-kill || rc=1; \
	$(SUITE_MAKE) --no-print-directory check-mem-kill-quiet MEM_LOG=kill-idle KILL_WHERE='a service' || rc=1; \
	$(SUITE_MAKE) --no-print-directory check-mem-kill-quiet MEM_LOG=kill-spin KILL_WHERE='kernelet code' || rc=1; \
	if [ $$rc -eq 0 ]; then echo "make mem-kill: PASS"; else echo "make mem-kill: FAIL"; fi; exit $$rc

# A kill of vCPU 1's carrier where it was not going to user mode: it must be
# noticed where KILL_WHERE says, end the sandbox within two seconds, before
# vCPU 0's tenant finishes, and leave nothing behind.
KILL_WHERE ?= a service
check-mem-kill-quiet:
	@f=$(MEM_LOGDIR)/$(MEM_LOG).log; rc=0; \
	sed 's/\r$$//' $$f | grep -E 'MEM-KILL|MEM-CHECK|RUN-MEM|fatal signal|lifeline closed|sandbox is dying|dying|evicting|kernelet: kills|carrier records'; \
	for pat in 'MEM-KILL-READY' 'RUN-MEM: the carrier of vcpu 1' \
	           'vcpu 1 carrier (pid' 'killed in $(KILL_WHERE)' \
	           'a carrier is gone, the sandbox is dying' \
	           'vcpu 0 carrier (pid' 'RUN-MEM: sandbox 0 was killed: reason 0x80000001' \
	           'RUN-MEM: no carrier left (module references: 0)'; do \
	  if grep -qF "$$pat" $$f; then echo "  ok      $$pat"; else echo "  MISSING $$pat"; rc=1; fi; \
	done; \
	if [ "$(KILL_WHERE)" = "a service" ]; then want='kills: 1 found in a service, 0 in kernelet code'; \
	else want='kills: 0 found in a service, 1 in kernelet code'; fi; \
	if grep -qF "$$want" $$f; then echo "  ok      $$want"; else echo "  BAD     not $$want"; rc=1; fi; \
	ms=$$(grep -o 'the sandbox ended [0-9]* ms after the kill' $$f | grep -o '[0-9]*' | head -1); \
	if [ -n "$$ms" ] && [ "$$ms" -le 2000 ]; then echo "  ok      the sandbox ended $$ms ms after the kill"; \
	else echo "  BAD     the sandbox did not end within 2000 ms of the kill ($${ms:-never})"; rc=1; fi; \
	if grep -qF 'MEM-DONE' $$f; then echo "  BAD     vCPU 0's tenant outlived the kill"; rc=1; fi; \
	if grep -q 'MEM-CHECK FAIL' $$f; then echo "  BAD     a check failed"; rc=1; fi; \
	$(call CHECK_UNLOAD,$$f); \
	for pat in $(CHECK_BAD) 'rcu: INFO' 'soft lockup'; do \
	  if grep -qF "$$pat" $$f; then echo "  BAD     the log contains $$pat"; grep -nF "$$pat" $$f | head -3; rc=1; \
	  else echo "  ok      no $$pat"; fi; \
	done; \
	if [ $$rc -eq 0 ]; then echo "make mem-kill, boot $(MEM_LOG): PASS"; else echo "make mem-kill, boot $(MEM_LOG): FAIL"; fi; exit $$rc

check-mem-kill:
	@f=$(MEM_LOGDIR)/kill.log; rc=0; \
	sed 's/\r$$//' $$f | grep -E 'MEM-CHECK|MEM-REWIND|RUN-MEM|lifeline closed|sandbox is dying|evicting' | tail -n 24; \
	if grep -q 'MEM-CHECK FAIL' $$f; then echo "  BAD     a check failed"; rc=1; fi; \
	n=$$(grep -ao 'MEM-REWIND checkpoints=[0-9]* rewinds=[0-9]*' $$f | tail -1); \
	cp=$$(echo "$$n" | sed 's/.*checkpoints=\([0-9]*\).*/\1/'); \
	rw=$$(echo "$$n" | sed 's/.*rewinds=//'); \
	if [ "$${cp:-0}" -ge 1000 ] && [ "$${rw:-1}" = 0 ]; then \
	  echo "  ok      the rewind check made $$cp checkpoints across the preemption, the signals and the stop, and none found the tenant's registers put back"; \
	else echo "  BAD     the rewind check: $${n:-no report}"; rc=1; fi; \
	if grep -qE 'vcpu 1 carrier \(pid [0-9]+\) lifeline closed, the sandbox is dying' $$f; then \
	  echo "  ok      the kill of vcpu 1's carrier was noticed on its way to user mode: Linux killed it, and its lifeline ended the sandbox"; \
	elif grep -qE 'vcpu 1 carrier \(pid [0-9]+\) has a fatal signal pending in a service' $$f && \
	     grep -qE 'vcpu 1 carrier \(pid [0-9]+\) dying, killed in a service' $$f; then \
	  echo "  ok      the kill of vcpu 1's carrier was noticed in a service ($$(grep -oE 'pending in a service \([0-9]+\)' $$f | head -1)), which ended the sandbox"; \
	else echo "  BAD     nothing noticed the kill of vcpu 1's carrier"; rc=1; fi; \
	for pat in 'RUN-MEM: preempted the carrier of vcpu 1' \
	           'is alive (state ' 'the carrier of vcpu 0 alive' \
	           'MEM-KILL survivor rounds=' \
	           'a carrier is gone, the sandbox is dying' \
	           'RUN-MEM: sandbox 0 was killed: reason 0x80000001' \
	           'RUN-MEM: no carrier left (module references: 0)' 'INIT: done'; do \
	  if grep -qF "$$pat" $$f; then echo "  ok      $$pat"; else echo "  MISSING $$pat"; rc=1; fi; \
	done; \
	ign=fffffffffffbfeff; \
	if grep -qF "signal dispositions: vcpu 1 carrier SigIgn $$ign SigBlk 0000000000000000, vcpu 0 carrier SigIgn $$ign" $$f; then \
	  echo "  ok      both carriers ignore every signal but SIGKILL and SIGSTOP, and block none (SigIgn $$ign)"; \
	else echo "  BAD     the carriers' signal dispositions: $$(grep -o 'signal dispositions: .*' $$f | tr -d '\r')"; rc=1; fi; \
	if grep -q 'after 2000 rounds of SIGQUIT, SIGABRT, SIGTSTP, SIGTTIN and SIGTTOU the carrier of vcpu 1 is alive (state [RS]), the carrier of vcpu 0 alive' $$f; then \
	  echo "  ok      2000 rounds of SIGQUIT, SIGABRT, SIGTSTP, SIGTTIN and SIGTTOU left both carriers alive and running"; \
	else echo "  BAD     the core-dump and stop signals: $$(grep -o 'after 2000 rounds.*' $$f | tr -d '\r')"; rc=1; fi; \
	n=$$(grep -cE 'kernelet: signal (3|6|20|21|22|15|10) ' $$f); \
	if [ "$$n" -eq 0 ]; then echo "  ok      none of them reached a carrier's queue: discarded when sent"; \
	else echo "  BAD     $$n of them reached the drain"; rc=1; fi; \
	if grep -q 'vcpu 1 carrier state [RS], after SIGSTOP T, after SIGCONT [RS]' $$f; then \
	  echo "  ok      SIGSTOP stopped the carrier of vcpu 1 (state T) and SIGCONT let it go on"; \
	else echo "  BAD     the carrier of vcpu 1 did not stop and go on"; rc=1; fi; \
	if grep -q 'vcpu 0 carrier (pid [0-9]*) lifeline closed' $$f; then echo "  ok      the carrier of vcpu 0 died with the sandbox"; \
	else echo "  MISSING the death of the carrier of vcpu 0"; rc=1; fi; \
	if grep -qF 'MEM-DONE' $$f; then echo "  BAD     the sandbox outlived the kill of a carrier"; rc=1; fi; \
	$(call CHECK_UNLOAD,$$f); \
	for pat in $(CHECK_BAD); do \
	  if grep -qF "$$pat" $$f; then echo "  BAD     the log contains $$pat"; grep -nF "$$pat" $$f | head -3; rc=1; \
	  else echo "  ok      no $$pat"; fi; \
	done; \
	if [ $$rc -eq 0 ]; then echo "make mem-kill, boot kill: PASS"; else echo "make mem-kill, boot kill: FAIL"; fi; exit $$rc

# E7: the area's entries survive reclaim. A 512 MiB sparse swap file on a
# virtio disk; the hog in run-mem pushes the guest into swap.
$(SWAP_IMG):
	mkdir -p $(MEM_LOGDIR)
	truncate -s 512M $@
	mkswap $@ >/dev/null

mem-pressure: $(SWAP_IMG)
	$(SUITE_MAKE) mem-boot MEM_ARGS="mode=pressure wait_ms=30000" MEM_RUNMODE=pressure \
	  MEM_LOG=pressure QEMU_EXTRA="-drive file=$(SWAP_IMG),if=virtio,format=raw"
	@$(SUITE_MAKE) --no-print-directory check-mem-log MEM_LOG=pressure

# E6 and E9: five boots, the medians of the per-boot medians.
MEM_PERF_BOOTS ?= 5
mem-perf:
	mkdir -p $(MEM_LOGDIR)
	rm -f $(MEM_LOGDIR)/perf-*.log
	@for i in $$(seq 1 $(MEM_PERF_BOOTS)); do \
	  $(SUITE_MAKE) mem-boot MEM_ARGS="mode=perf rounds=8 rounds9=3" MEM_LOG=perf-$$i MEM_TIMEOUT=300 || exit 1; \
	  echo "  boot perf-$$i done"; \
	done
	@test -n "$(BOOTS_ONLY)" || $(SUITE_MAKE) --no-print-directory check-mem-perf

check-mem-perf:
	@fail=0; for f in $(MEM_LOGDIR)/perf-*.log; do \
	  b=$$(basename $$f .log); \
	  if $(SUITE_MAKE) --no-print-directory check-mem-log MEM_LOG=$$b MEM_TARGET="mem-perf, boot $$b" >/dev/null 2>&1; then \
	    echo "  ok      boot $$b"; \
	  else echo "  BAD     boot $$b failed its checks"; fail=$$((fail+1)); fi; \
	done; \
	python3 poc/tests/mem/mem-perf.py $(MEM_LOGDIR) || fail=$$((fail+1)); \
	if [ $$fail -eq 0 ]; then echo "make mem-perf: PASS"; else echo "make mem-perf: FAIL ($$fail)"; \
	  test -n "$(REPORT_ONLY)" || exit 1; fi

# The mem tests; mem-perf is a measurement, run by `bench`.
mem: mem-func mem-r2 mem-conc mem-kill mem-pressure

# --- boot and validation ------------------------------------------------

hello:
	$(SUITE_MAKE) KLET_KERNEL=hello linux stage-hello initramfs
	$(SUITE_MAKE) run
	cp $(SERIAL) $(BUILD)/serial-hello.log
	@$(SUITE_MAKE) --no-print-directory check-log

# The same physical image pages serve different virtual mappings concurrently.
pie:
	$(SUITE_MAKE) KLET_KERNEL=piecheck linux stage-pie initramfs
	$(SUITE_MAKE) run SERIAL=$(BUILD)/serial-pie.log
	@grep -q 'PIE-TEST: PASS concurrent same-kind instances' $(BUILD)/serial-pie.log
	@test "$$(grep -c 'PIE sharing: sandboxes .* distinct mappings, .* shared pages, .* private pages each' $(BUILD)/serial-pie.log)" -ge 2
	@if grep -qE 'PIE-TEST: FAIL|PIE-CHECK.*FAIL|Kernel panic' $(BUILD)/serial-pie.log; then \
	  tail -80 $(BUILD)/serial-pie.log; exit 1; fi
	@rc=0; $(call CHECK_UNLOAD,$(BUILD)/serial-pie.log); \
	for pat in $(CHECK_BAD); do \
	  if grep -qF "$$pat" $(BUILD)/serial-pie.log; then \
	    echo "  BAD     the log contains $$pat"; rc=1; fi; \
	done; exit $$rc
	@echo "make pie: PASS"

# Three boots of the same image: the probe itself, ended by a SIGKILL to its
# carrier; then the same tenant under a seccomp filter that kills it on its
# endless system call; then the probe ended by KLET_KILL, which leaves the
# spinning carrier to the eviction sweep.
PROBE_LOG          := $(BUILD)/serial-probe.log
PROBE_SECCOMP_LOG  := $(BUILD)/serial-probe-seccomp.log
PROBE_KLETKILL_LOG := $(BUILD)/serial-probe-klet-kill.log
probe:
	rm -f $(PROBE_LOG) $(PROBE_SECCOMP_LOG) $(PROBE_KLETKILL_LOG)
	$(SUITE_MAKE) KLET_KERNEL=probe linux stage-probe initramfs
	$(SUITE_MAKE) run
	cp $(SERIAL) $(PROBE_LOG)
	$(SUITE_MAKE) KLET_KERNEL=probe PROBE_RUNMODE=seccomp stage-probe initramfs
	$(SUITE_MAKE) run
	cp $(SERIAL) $(PROBE_SECCOMP_LOG)
	$(SUITE_MAKE) KLET_KERNEL=probe PROBE_RUNMODE=klet-kill stage-probe initramfs
	$(SUITE_MAKE) run
	cp $(SERIAL) $(PROBE_KLETKILL_LOG)
	@rc=0; \
	$(SUITE_MAKE) --no-print-directory check-probe-log || rc=1; \
	$(SUITE_MAKE) --no-print-directory check-probe-seccomp || rc=1; \
	$(SUITE_MAKE) --no-print-directory check-probe-klet-kill || rc=1; \
	if [ $$rc -eq 0 ]; then echo "make probe: PASS"; else echo "make probe: FAIL"; fi; exit $$rc

# Two boots, both with preempt=none so that Linux will not preempt kernel code:
# first the control with the watch timer off, then the real run with it on.
YIELD_CMDLINE := console=ttyS0 panic=-1 preempt=none rcupdate.rcu_cpu_stall_timeout=3
YIELD_OFF_LOG := $(BUILD)/serial-yield-off.log

yield:
	$(SUITE_MAKE) KLET_KERNEL=yieldk linux
	$(SUITE_MAKE) KLET_KERNEL=yieldk WATCH=0 stage-yield initramfs
	$(SUITE_MAKE) run KERNEL_CMDLINE="$(YIELD_CMDLINE)" TIMEOUT=$(call boot_timeout,180)
	cp $(SERIAL) $(YIELD_OFF_LOG)
	$(SUITE_MAKE) KLET_KERNEL=yieldk WATCH=1 stage-yield initramfs
	$(SUITE_MAKE) run KERNEL_CMDLINE="$(YIELD_CMDLINE)" TIMEOUT=$(call boot_timeout,180)
	cp $(SERIAL) $(BUILD)/serial-yield-on.log
	@$(SUITE_MAKE) --no-print-directory check-yield-log

# Everything the log must contain, and everything it must not.
CHECK_BAD := 'BUG:' 'Oops' 'WARNING:' 'Call Trace' 'switching to a task already running'

# The control boot (tick off) is expected to starve the competitor, so it is
# reported rather than asserted; the real boot (tick on) is asserted.
check-yield-log:
	@test -f $(YIELD_OFF_LOG) || { echo "check-log: no $(YIELD_OFF_LOG)"; exit 1; }
	@test -f $(SERIAL) || { echo "check-log: no $(SERIAL)"; exit 1; }
	@echo "=== control boot: preempt=none, watch timer OFF ================="
	@sed -n '/INIT: loading endovisor.ko/,$$p' $(YIELD_OFF_LOG) | sed 's/\r$$//'
	@echo "=== real boot: preempt=none, watch timer ON ====================="
	@sed -n '/INIT: loading endovisor.ko/,$$p' $(SERIAL) | sed 's/\r$$//'
	@echo "================================================================"
	@echo "--- the two checksums -------------------------------------------"
	@grep -ho 'yield: checksum 0x[0-9a-f]*' $(YIELD_OFF_LOG) $(SERIAL) | sed 's/^/  kernelet  /'
	@grep -ho 'competitor reference checksum 0x[0-9a-f]*' $(YIELD_OFF_LOG) $(SERIAL) | sed 's/^/  reference /'
	@rc=0; \
	off=$$(grep -ho 'yield: checksum 0x[0-9a-f]*' $(YIELD_OFF_LOG) | head -1 | sed 's/.*0x//'); \
	on=$$(grep -ho 'yield: checksum 0x[0-9a-f]*' $(SERIAL) | head -1 | sed 's/.*0x//'); \
	ref=$$(grep -ho 'competitor reference checksum 0x[0-9a-f]*' $(SERIAL) | head -1 | sed 's/.*0x//'); \
	test -n "$$on" && echo "  ok      the kernelet computed a checksum with the watch on" || \
	  { echo "  MISSING the kernelet's checksum with the watch on"; rc=1; }; \
	if [ -n "$$on" ] && [ "$$on" = "$$off" ]; then \
	  echo "  ok      checksum identical with the watch on and off ($$on)"; \
	else echo "  BAD     checksum differs: watch on $$on, watch off $$off"; rc=1; fi; \
	if [ -n "$$on" ] && [ "$$on" = "$$ref" ]; then \
	  echo "  ok      checksum identical to the user-space reference ($$ref)"; \
	else echo "  BAD     checksum differs from the reference: $$on vs $$ref"; rc=1; fi; \
	y=$$(grep -o '[0-9]* voluntary yield(s)' $(SERIAL) | tail -1 | sed 's/ .*//'); \
	u=$$(grep -o '[0-9]* upcall(s)' $(SERIAL) | tail -1 | sed 's/ .*//'); \
	if [ -n "$$y" ] && [ "$$y" -ge 100 ]; then \
	  echo "  ok      the kernelet gave the processor back $$y time(s), after $$u virtual-interrupt upcall(s)"; \
	else echo "  BAD     the kernelet gave the processor back only $${y:-0} time(s)"; rc=1; fi; \
	yoff=$$(grep -o '[0-9]* voluntary yield(s)' $(YIELD_OFF_LOG) | tail -1 | sed 's/ .*//'); \
	uoff=$$(grep -o '[0-9]* upcall(s)' $(YIELD_OFF_LOG) | tail -1 | sed 's/ .*//'); \
	if [ "$${uoff:-0}" -eq 0 ] && [ "$${yoff:-0}" -le 5 ]; then \
	  echo "  ok      the control boot took 0 upcalls and yielded only $${yoff:-0} time(s), during setup"; \
	else echo "  BAD     the control boot yielded $$yoff times and took $$uoff upcalls"; rc=1; fi; \
	gon=$$(sed 's/\r$$//' $(SERIAL) | grep -o 'competitor progress .* at t+[0-9]*ms' | sed 's/.*t+//;s/ms//' | awk 'NR>1{d=$$1-p; if(d>m)m=d} {p=$$1} END{print m+0}'); \
	goff=$$(sed 's/\r$$//' $(YIELD_OFF_LOG) | grep -o 'competitor progress .* at t+[0-9]*ms' | sed 's/.*t+//;s/ms//' | awk 'NR>1{d=$$1-p; if(d>m)m=d} {p=$$1} END{print m+0}'); \
	echo "  info    longest gap between the competitor's reports: $${gon}ms with the watch on, $${goff}ms with it off"; \
	if [ "$${gon:-99999}" -lt 1000 ]; then \
	  echo "  ok      the competitor never stalled for a second with the watch on"; \
	else echo "  BAD     the competitor stalled for $${gon}ms with the watch on"; rc=1; fi; \
	if [ "$${goff:-0}" -ge 1000 ]; then \
	  echo "  ok      the competitor stalled for $${goff}ms with the watch off (the control)"; \
	else echo "  BAD     the control did not starve the competitor ($${goff}ms)"; rc=1; fi; \
	son=$$(grep -c 'rcu:.*stall' $(SERIAL) || true); \
	soff=$$(grep -c 'rcu:.*stall' $(YIELD_OFF_LOG) || true); \
	echo "  info    RCU stall reports: $$son with the watch on, $$soff with it off"; \
	if [ "$$son" -eq 0 ]; then echo "  ok      no RCU stall with the watch on"; \
	else echo "  BAD     RCU stalled with the watch on"; rc=1; fi; \
	for pat in 'INIT: unloading endovisor' 'INIT: done'; do \
	  if grep -qF "$$pat" $(SERIAL); then echo "  ok      $$pat"; \
	  else echo "  MISSING $$pat"; rc=1; fi; \
	done; \
	$(call CHECK_UNLOAD,$(YIELD_OFF_LOG)); \
	$(call CHECK_UNLOAD,$(SERIAL)); \
	for f in $(YIELD_OFF_LOG) $(SERIAL); do \
	  for pat in $(CHECK_BAD); do \
	    if grep -qF "$$pat" $$f; then \
	      echo "  BAD     $$(basename $$f) contains $$pat"; \
	      grep -nF "$$pat" $$f | head -3; rc=1; \
	    else echo "  ok      $$(basename $$f): no $$pat"; fi; \
	  done; \
	done; \
	if [ $$rc -eq 0 ]; then echo "make yield: PASS"; else echo "make yield: FAIL"; fi; \
	exit $$rc

check-probe-log:
	@test -f $(PROBE_LOG) || { echo "check-log: no $(PROBE_LOG)"; exit 1; }
	@echo "--- serial log, from the module load to the end -----------------"
	@sed -n '/INIT: loading endovisor.ko/,$$p' $(PROBE_LOG) | sed 's/\r$$//'
	@echo "----------------------------------------------------------------"
	@rc=0; \
	n=$$(grep -c 'probe: illegal instruction at' $(PROBE_LOG)); \
	if [ "$$n" -eq 2 ]; then echo "  ok      two illegal instructions in a row, both handed over as trap 6"; \
	else echo "  BAD     $$n illegal instruction(s) handed over, not 2"; rc=1; fi; \
	n=$$(grep -c 'is trap [0-9]* -> exception; ignored again' $(PROBE_LOG)); \
	if [ "$$n" -eq 4 ]; then echo "  ok      each of the four fault signals was ignored again after the drain took it"; \
	else echo "  BAD     $$n fault signal(s) ignored again, not 4"; rc=1; fi; \
	if grep -qE 'holder: vcpu 0 carrier \(pid [0-9]+\) SigIgn fffffffffffbfeff SigBlk 0000000000000000 SigPnd 0000000000000000' $(PROBE_LOG); then \
	  echo "  ok      after the faults, the vCPU carrier ignores every signal but SIGKILL and SIGSTOP again"; \
	else echo "  BAD     the vCPU carrier's signals after the faults: $$(grep -o 'holder: vcpu 0 carrier .*Sig.*' $(PROBE_LOG) | tr -d '\r')"; rc=1; fi; \
	if grep -qF 'probe: a write of 2147483648 bytes refused: no memory for its buffer' $(PROBE_LOG); then \
	  echo "  ok      a 2 GiB write was refused for want of a buffer: the endovisor refused the oversized allocation"; \
	else echo "  MISSING probe: a write of 2147483648 bytes refused: no memory for its buffer"; rc=1; fi; \
	for pat in 'probe: demand paging: read back "PROBE-OK"' \
	           'probe: breakpoint before' \
	           'probe: general protection fault at' \
	           'probe: spinning inside the kernelet at depth 0' \
	           'holder: sandbox 0 before the end: state 3 (running)' \
	           'holder: SIGKILL to the carrier of vcpu 0 (pid' \
	           'dying, killed in kernelet code' \
	           'kernelet: kills: 0 found in a service, 1 in kernelet code by the watch timer' \
	           'a carrier is gone, the sandbox is dying' \
	           'kernelet: sandbox 0 exited: killed, reason 0x80000001 (a carrier is gone)' \
	           'holder: sandbox 0 was killed: reason 0x80000001' \
	           'RUN-TEST: /holder run -k -c /sys/fs/cgroup/sandbox --kill-after 1000 probe 1 exited 129' \
	           'INIT: unloading endovisor' 'INIT: done'; do \
	  if grep -qF "$$pat" $(PROBE_LOG); then echo "  ok      $$pat"; \
	  else echo "  MISSING $$pat"; rc=1; fi; \
	done; \
	$(call CHECK_UNLOAD,$(PROBE_LOG)); \
	for pat in $(CHECK_BAD); do \
	  if grep -qF "$$pat" $(PROBE_LOG); then \
	    echo "  BAD     the log contains $$pat"; \
	    grep -nF "$$pat" $(PROBE_LOG) | head -3; rc=1; \
	  else echo "  ok      no $$pat"; fi; \
	done; \
	if [ $$rc -eq 0 ]; then echo "make probe, boot probe: PASS"; else echo "make probe, boot probe: FAIL"; fi; \
	exit $$rc

# The probe's tenant under a seccomp filter that kills on system call 1000.
# Seccomp runs before the syscall hook, so the kernelet never sees that call: Linux
# forces SIGSYS on the carrier as a fatal signal, the resume hook must leave it
# for Linux to deliver rather than drain it, and the carrier's death must end
# the sandbox by itself. A drained SIGSYS would let the tenant run on, and its
# next system call would hit seccomp's WARN for a task it had already killed.
check-probe-seccomp:
	@test -f $(PROBE_SECCOMP_LOG) || { echo "check-log: no $(PROBE_SECCOMP_LOG)"; exit 1; }
	@echo "--- $$(basename $(PROBE_SECCOMP_LOG)), from the module load to the end ---"
	@sed -n '/INIT: loading endovisor.ko/,$$p' $(PROBE_SECCOMP_LOG) | sed 's/\r$$//'
	@echo "----------------------------------------------------------------"
	@f=$(PROBE_SECCOMP_LOG); rc=0; \
	for pat in 'holder: carrier of vcpu 0: seccomp filter installed: system call 1000 kills the process' \
	           'probe: demand paging: read back "PROBE-OK"' \
	           'probe: general protection fault at' \
	           'kernelet: sandbox 0: vcpu 0 carrier (pid' \
	           'has signal 31 pending that Linux made fatal (seccomp killed it); left for Linux to deliver' \
	           'ended by signal 31' \
	           'a carrier is gone, the sandbox is dying' \
	           'holder: sandbox 0 was killed: reason 0x80000001' \
	           'holder: no carrier left (module references: 0)' \
	           'INIT: unloading endovisor' 'INIT: done'; do \
	  if grep -qF "$$pat" $$f; then echo "  ok      $$pat"; \
	  else echo "  MISSING $$pat"; rc=1; fi; \
	done; \
	if grep -qF 'probe: spinning inside the kernelet' $$f; then \
	  echo "  BAD     the kernelet saw the system call the filter kills on"; rc=1; \
	else echo "  ok      the kernelet never saw the system call the filter kills on"; fi; \
	if grep -qE 'kernelet: signal 31 .* dropped' $$f; then \
	  echo "  BAD     the drain took the SIGSYS"; rc=1; \
	else echo "  ok      the drain left the SIGSYS in the queue"; fi; \
	$(call CHECK_UNLOAD,$$f); \
	for pat in $(CHECK_BAD); do \
	  if grep -qF "$$pat" $$f; then \
	    echo "  BAD     the log contains $$pat"; \
	    grep -nF "$$pat" $$f | head -3; rc=1; \
	  else echo "  ok      no $$pat"; fi; \
	done; \
	if [ $$rc -eq 0 ]; then echo "make probe, boot probe-seccomp: PASS"; else echo "make probe, boot probe-seccomp: FAIL"; fi; \
	exit $$rc

# uapi-check's checks, every one of which must pass (poc/tests/hello/uapi-check.c).
UAPI_CHECKS := 129
# The probe ended by KLET_KILL: the sandbox is marked dying first, so the
# watch timer stops and leaves the carrier spinning in kernelet code to the
# eviction sweep, which the kill arms because no root carrier is left to.
check-probe-klet-kill:
	@test -f $(PROBE_KLETKILL_LOG) || { echo "check-log: no $(PROBE_KLETKILL_LOG)"; exit 1; }
	@echo "--- $$(basename $(PROBE_KLETKILL_LOG)), from the module load to the end ---"
	@sed -n '/INIT: loading endovisor.ko/,$$p' $(PROBE_KLETKILL_LOG) | sed 's/\r$$//' | grep -vE 'kernelet: signal|probe: '
	@echo "----------------------------------------------------------------"
	@f=$(PROBE_KLETKILL_LOG); rc=0; \
	for pat in 'probe: spinning inside the kernelet at depth 0' \
	           'holder: KLET_KILL(1) after 1000 ms' \
	           'kernelet: sandbox 0: killed by its holder, the sandbox is dying; 1 carrier(s) left' \
	           'kernelet: arming the eviction sweep' \
	           'evicting vcpu carrier' \
	           'dying (evicted)' \
	           'kernelet: sandbox 0 exited: killed, reason 0x1 (killed by its holder)' \
	           'holder: sandbox 0 was killed: reason 0x1' \
	           'RUN-TEST: /holder run -k -c /sys/fs/cgroup/sandbox --klet-kill-after 1000 probe 1 exited 129' \
	           'kernelet: kills: 0 found in a service, 0 in kernelet code by the watch timer' \
	           'INIT: unloading endovisor' 'INIT: done'; do \
	  if grep -qF "$$pat" $$f; then echo "  ok      $$pat"; \
	  else echo "  MISSING $$pat"; rc=1; fi; \
	done; \
	$(call CHECK_UNLOAD,$$f); \
	for pat in $(CHECK_BAD); do \
	  if grep -qF "$$pat" $$f; then \
	    echo "  BAD     the log contains $$pat"; \
	    grep -nF "$$pat" $$f | head -3; rc=1; \
	  else echo "  ok      no $$pat"; fi; \
	done; \
	if [ $$rc -eq 0 ]; then echo "make probe, boot probe-klet-kill: PASS"; else echo "make probe, boot probe-klet-kill: FAIL"; fi; \
	exit $$rc

check-log:
	@test -f $(SERIAL) || { echo "check-log: no $(SERIAL)"; exit 1; }
	@echo "--- serial log, from the module load to the end -----------------"
	@sed -n '/INIT: loading endovisor.ko/,$$p' $(SERIAL) | sed 's/\r$$//'
	@echo "----------------------------------------------------------------"
	@rc=0; \
	stub=$$(grep -o 'service stub: [0-9]* cycles through the stack switch, [0-9]* for the service body alone' $(SERIAL) | head -1); \
	if [ -n "$$stub" ]; then echo "  ok      $$stub"; \
	else echo "  MISSING the service stub measurement"; rc=1; fi; \
	heap=$$(grep -o 'heap: a 64-byte allocation and its free, [0-9]* cycles the pair' $(SERIAL) | head -1); \
	if [ -n "$$heap" ]; then echo "  ok      $$heap"; \
	else echo "  MISSING the heap measurement"; rc=1; fi; \
	u=$$(grep -oE 'UAPI-CHECK: done: [0-9]+ ok, [0-9]+ failed' $(SERIAL) | head -1); \
	if [ "$$u" = "UAPI-CHECK: done: $(UAPI_CHECKS) ok, 0 failed" ]; then echo "  ok      $$u"; \
	else echo "  BAD     uapi-check: $${u:-no summary}, expected $(UAPI_CHECKS) ok"; \
	  grep -F 'UAPI-CHECK: FAIL' $(SERIAL) | head; rc=1; fi; \
	for pat in 'RUN-TEST: /hello.console: Hello, world' 'RUN-TEST: /hello.log: vOSTD up: grant' \
	           'kernelet: stopped, exit code 0' \
	           'arrived as kernelet/0/0: address space emptied, every signal ignored, dumpable 1 -> 0' \
	           'every virtual CPU' \
	           'holder: sandbox 0 at its end: state 5 (exited), 1 vcpu(s), 4096 KiB granted' \
	           'holder: sandbox 0 exited: the kernel proper powered off, exit code 0' \
	           'RUN-TEST: /holder run -c /sys/fs/cgroup/sandbox --console /hello.console --log /hello.log hello 1 exited 0' \
	           'INIT: unloading endovisor' 'INIT: done'; do \
	  if grep -qF "$$pat" $(SERIAL); then echo "  ok      $$pat"; \
	  else echo "  MISSING $$pat"; rc=1; fi; \
	done; \
	if grep -qF 'kernelet: Hello, world' $(SERIAL); then \
	  echo "  BAD     the console line went to the kernel log, not to the console file"; rc=1; \
	else echo "  ok      the kernel proper's console line went to the console file, not to the kernel log"; fi; \
	$(call CHECK_UNLOAD,$(SERIAL)); \
	for pat in $(CHECK_BAD); do \
	  if grep -qF "$$pat" $(SERIAL); then \
	    echo "  BAD     the log contains $$pat"; \
	    grep -nF "$$pat" $(SERIAL) | head -3; rc=1; \
	  else echo "  ok      no $$pat"; fi; \
	done; \
	if [ $$rc -eq 0 ]; then echo "make hello: PASS"; else echo "make hello: FAIL"; fi; \
	exit $$rc


clean-runtime: clean-poc
.PHONY: clean-poc
clean-poc:
	rm -f $(HELLO_ELF) $(PROBE_ELF) $(YIELD_ELF) $(SCHED_ELF) $(CURDIR)/poc/kernels/mem/mem
	rm -f $(HOLDER) $(RUNTEST) $(addprefix $(BUILD)/,yield-rival uapi-check run-pie run-sched run-mem)
	rm -rf $(MEM_LOGDIR) $(BENCH_OUT)
endif
