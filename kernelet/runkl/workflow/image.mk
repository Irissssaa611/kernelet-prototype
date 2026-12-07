# SPDX-License-Identifier: MPL-2.0
# The workflow supplies the stamp and recipe while holding its workspace lock.
empty :=
space := $(empty) $(empty)
escape = $(subst $(space),\$(space),$(subst $$,$$$$,$(1)))

.PHONY: image
ifeq ($(strip $(IMAGE_STAMP)),)
workflow_dir := $(abspath $(dir $(lastword $(MAKEFILE_LIST))))
image:
	+$(MAKE) -C "$(workflow_dir)/../.." build-runkl-image DOCKERFILE="$(CURDIR)/Dockerfile"
else
image: $(call escape,$(IMAGE_STAMP))

# Directory mtime also catches adding or removing an optional Docker ignore file.
$(call escape,$(IMAGE_STAMP)): $(call escape,$(DOCKERFILE)) $(IMAGE_INPUTS) $(MAKEFILE_LIST) . $(wildcard .dockerignore $(notdir $(DOCKERFILE)).dockerignore)
	$(RUNKL_BUILD_IMAGE)
endif
