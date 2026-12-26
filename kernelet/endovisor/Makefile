# Kbuild file for the endovisor.
#
# Built from the parent directory: make module DIR=endovisor
#
# The module carries no kernelet image: an image is a file of its own, which
# the holder registers as a kind (KLET_KIND_REGISTER) and image.c loads and
# relocates. One endovisor.ko serves every kernel proper.
# `make module` names the Kernelet tree, which a staged copy of this directory
# is not inside.
KLET_ROOT ?= $(abspath $(src)/..)
include $(KLET_ROOT)/typedio/abi.mk
ccflags-y += -I$(TYPEDIO_INCLUDE)
obj-m += endovisor.o

endovisor-y := main.o image.o sandbox.o balloon.o agent_channel.o carrier.o space.o usercopy.o evict.o irq_return.o watch.o sched.o slice.o switch.o

# objtool does not understand a function that returns on a different stack
# than it was called on.
OBJECT_FILES_NON_STANDARD_switch.o := y

targets += offsets.s offsets.h
$(obj)/switch.o: $(obj)/offsets.h
$(obj)/offsets.h: $(obj)/offsets.s FORCE
	$(call filechk,offsets,__KLET_OFFSETS_H__)

endovisor-y += typedio.o typedio_block.o typedio_vsock.o typedio_rust.o
# The parent Makefile links the Cargo host archive into this relocatable object.
# Run the same objtool pass as Kbuild C objects after copying it.
quiet_cmd_typedio_copy = COPY    $@
      cmd_typedio_copy = cp $< $@ $(cmd_objtool)
$(obj)/typedio_rust.o: objtool-args += --link
$(obj)/typedio_rust.o: $(src)/typedio_rust.o_prebuilt FORCE
	$(call if_changed,typedio_copy)
targets += typedio_rust.o

$(addprefix $(obj)/,$(endovisor-y)) $(obj)/offsets.s: $(TYPEDIO_HEADER)
