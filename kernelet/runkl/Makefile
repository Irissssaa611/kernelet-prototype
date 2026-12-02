# SPDX-License-Identifier: MPL-2.0

CARGO ?= cargo
TARGET ?= x86_64-unknown-linux-gnu
TARGET_DIR ?= ../.build/runkl-rust

.PHONY: release format docs install-profile crates check test
BUILD_RELEASE = RUSTFLAGS="-C target-feature=+crt-static" $(CARGO) build --locked --offline --release --target "$(TARGET)" --target-dir "$(TARGET_DIR)"

release:
	$(BUILD_RELEASE) --workspace

crates:
	$(CARGO) fetch --locked --target "$(TARGET)"

install-profile:
	$(BUILD_RELEASE) -p runkl --example podman_profile
	install -Dm755 "$(OUT)/examples/podman_profile" "$(DESTDIR)/opt/runkl/podman_profile"
	install -Dm644 host/examples/podman/containers.conf "$(DESTDIR)/etc/containers/containers.conf.d/90-runkl.conf"
	install -Dm644 host/examples/podman/profile-hook.json "$(DESTDIR)/opt/runkl/podman-hooks/90-profile.json"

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
OUT = $(TARGET_DIR)/$(TARGET)/release
.PHONY: install
install: release
	install -Dm755 host/containerd/containerd-shim-runkl-v2 "$(DESTDIR)/usr/bin/containerd-shim-runkl-v2"
	install -Dm755 host/containerd/runc "$(DESTDIR)/usr/libexec/runkl/containerd/runc"
	install -Dm755 "$(OUT)/runkl" "$(DESTDIR)/usr/bin/runkl"
	install -Dm755 "$(OUT)/runkl-agent" "$(DESTDIR)/usr/libexec/runkl/runkl-agent"
	install -Dm755 "$(OUT)/runkl-sandbox" "$(DESTDIR)/usr/libexec/runkl/runkl-sandbox"
	install -Dm644 "$(IMAGE)" "$(DESTDIR)/usr/libexec/runkl/asterinas.image"
