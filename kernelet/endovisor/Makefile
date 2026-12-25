# Kbuild file for the endovisor.
#
# Built from the parent directory: make module DIR=endovisor
#
# The module carries no kernelet image: an image is a file of its own, which
# the holder registers as a kind (KLET_KIND_REGISTER) and image.c loads and
# relocates. One endovisor.ko serves every kernel proper.
obj-m += endovisor.o

endovisor-y := main.o image.o sandbox.o balloon.o agent_channel.o carrier.o space.o usercopy.o evict.o irq_return.o watch.o sched.o slice.o switch.o

# objtool does not understand a function that returns on a different stack
# than it was called on.
OBJECT_FILES_NON_STANDARD_switch.o := y

targets += offsets.s offsets.h
$(obj)/switch.o: $(obj)/offsets.h
$(obj)/offsets.h: $(obj)/offsets.s FORCE
	$(call filechk,offsets,__KLET_OFFSETS_H__)
