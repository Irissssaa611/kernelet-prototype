# SPDX-License-Identifier: MPL-2.0

CARGO ?= cargo
TARGET ?= x86_64-unknown-linux-gnu
TARGET_DIR ?= ../.build/runkl-rust
OUT = $(TARGET_DIR)/$(TARGET)/release
RUNTIME_BINS = $(addprefix $(OUT)/,runkl runkl-agent runkl-sandbox)

.PHONY: release format docs install-profile crates check test
BUILD_RELEASE = RUSTFLAGS="-C target-feature=+crt-static" $(CARGO) build --locked --offline --release --target "$(TARGET)" --target-dir "$(TARGET_DIR)"

.PHONY: force-build
release: $(RUNTIME_BINS)

# Let Cargo track source, build-script and configuration dependencies. Make
# propagates only changed output mtimes to the installed files below.
$(RUNTIME_BINS) &: force-build
	$(BUILD_RELEASE) --workspace

crates:
	$(CARGO) fetch --locked --target "$(TARGET)"

$(OUT)/examples/podman_profile: force-build
	$(BUILD_RELEASE) -p runkl --example podman_profile

docs:
	$(CARGO) doc --locked --workspace --no-deps --document-private-items --target-dir "$(TARGET_DIR)"

format:
	$(CARGO) fmt --all

check:
	$(CARGO) fmt --all -- --check
	$(CARGO) clippy --locked --offline --workspace --all-targets --target-dir "$(TARGET_DIR)" -- -D warnings

test:
	$(CARGO) test --locked --offline --workspace --all-targets --target-dir "$(TARGET_DIR)"
	$(CARGO) test --locked --offline --workspace --doc --target-dir "$(TARGET_DIR)"

# The kernelet build produces the image separately from these Linux binaries.
IMAGE ?= ../.build/asterinas.image
.PHONY: install
INSTALLED_PROGRAMS = $(addprefix $(DESTDIR)/,usr/bin/containerd-shim-runkl-v2 \
    usr/libexec/runkl/containerd/runc usr/bin/runkl usr/libexec/runkl/runkl-agent \
    usr/libexec/runkl/runkl-sandbox opt/runkl/podman_profile)
INSTALLED_DATA = $(addprefix $(DESTDIR)/,usr/libexec/runkl/asterinas.image \
    etc/docker/daemon.json etc/containers/storage.conf \
    etc/containers/containers.conf.d/90-runkl.conf opt/runkl/podman-hooks/90-profile.json)
INSTALL_INPUTS = $(DESTDIR)/usr/libexec/runkl/.install-inputs

# A caller may select a different, older build directory or kernel image.
$(INSTALL_INPUTS): force-build
	@mkdir -p "$(@D)"
	@set -eu; tmp=$$(mktemp "$@.XXXXXX"); trap 'rm -f "$$tmp"' EXIT; \
	  printf '%s\n' '$(abspath $(OUT))' '$(abspath $(IMAGE))' '$(CURDIR)' > "$$tmp"; \
	  if ! cmp -s "$$tmp" "$@"; then mv "$$tmp" "$@"; fi

install: $(filter-out $(DESTDIR)/opt/runkl/podman_profile,$(INSTALLED_PROGRAMS)) \
    $(DESTDIR)/usr/libexec/runkl/asterinas.image $(DESTDIR)/etc/docker/daemon.json
install-profile: $(DESTDIR)/opt/runkl/podman_profile \
    $(DESTDIR)/etc/containers/storage.conf $(DESTDIR)/etc/containers/containers.conf.d/90-runkl.conf \
    $(DESTDIR)/opt/runkl/podman-hooks/90-profile.json

$(DESTDIR)/usr/bin/containerd-shim-runkl-v2: host/containerd/containerd-shim-runkl-v2
$(DESTDIR)/usr/libexec/runkl/containerd/runc: host/containerd/runc
$(DESTDIR)/usr/bin/runkl: $(OUT)/runkl
$(DESTDIR)/usr/libexec/runkl/runkl-agent: $(OUT)/runkl-agent
$(DESTDIR)/usr/libexec/runkl/runkl-sandbox: $(OUT)/runkl-sandbox
$(DESTDIR)/usr/libexec/runkl/asterinas.image: $(IMAGE)
$(DESTDIR)/etc/docker/daemon.json: ../tools/docker/manager-daemon.json
$(DESTDIR)/opt/runkl/podman_profile: $(OUT)/examples/podman_profile
$(DESTDIR)/etc/containers/storage.conf: host/examples/podman/storage.conf
$(DESTDIR)/etc/containers/containers.conf.d/90-runkl.conf: host/examples/podman/containers.conf
$(DESTDIR)/opt/runkl/podman-hooks/90-profile.json: host/examples/podman/profile-hook.json

$(INSTALLED_PROGRAMS):
	install -Dm755 "$<" "$@"

$(INSTALLED_DATA):
	install -Dm644 "$<" "$@"

$(INSTALLED_PROGRAMS) $(INSTALLED_DATA): Makefile $(INSTALL_INPUTS)
