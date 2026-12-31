# Shared ABI generation for module, launcher and userspace builds.
# Resolve paths from this fragment, independently of the caller's working directory.
TYPEDIO_ROOT := $(abspath $(dir $(lastword $(MAKEFILE_LIST)))/..)
TYPEDIO_INCLUDE := $(TYPEDIO_ROOT)/.build/include
TYPEDIO_HEADER := $(TYPEDIO_INCLUDE)/typedio_abi_generated.h
$(TYPEDIO_HEADER): $(TYPEDIO_ROOT)/typedio/core/export_abi.py $(TYPEDIO_ROOT)/typedio/core/src/abi.rs
	@mkdir -p "$(@D)"
	@tmp=$$(mktemp "$@.XXXXXX"); trap 'rm -f "$$tmp"' EXIT; \
		python3 $(TYPEDIO_ROOT)/typedio/core/export_abi.py --output "$$tmp" && mv "$$tmp" "$@"
