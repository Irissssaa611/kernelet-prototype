/* SPDX-License-Identifier: GPL-2.0 */
/* The freestanding PIE layout consumed by the endovisor. */
/*  */
/* All load segments have fixed, page-aligned offsets from the image base. */
/* Code and read-only data can share physical pages across mappings; */
/* writable data, including relocated pointers, belongs to each sandbox. */
OUTPUT_FORMAT(elf64-x86-64)
OUTPUT_ARCH(i386:x86-64)
ENTRY(kernelet_entry_table)

PHDRS
{
    text PT_LOAD FILEHDR PHDRS FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    data PT_LOAD FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(6);
    smap 0x6b6c6574 FLAGS(4); /* PT_KLET_SMAP */
    fixups 0x6b6c6575 FLAGS(4); /* PT_KLET_FIXUPS */
}

SECTIONS
{
    /* The unwinder looks up PCs in this image's relocated text interval. */
    HIDDEN(__executable_start = .);
    . = SIZEOF_HEADERS;
    .text : {
        *(.text .text.*)
        HIDDEN(__etext = .);
        /* Keep the end sentinel inside a load segment for relative relocations. */
        BYTE(0)
    } :text

    . = ALIGN(4096);
    .klet_smap : ALIGN(4) { KEEP(*(.klet_smap)) } :rodata :smap
    .rodata : { *(.rodata .rodata.*) } :rodata
    /* A single freestanding image needs only the static FDE lookup backend. */
    .eh_frame : {
        HIDDEN(__eh_frame = .);
        KEEP(*(.eh_frame))
        LONG(0)
    } :rodata
    .eh_frame_hdr : { *(.eh_frame_hdr) } :rodata
    .dynsym : { *(.dynsym) } :rodata
    .dynstr : { *(.dynstr) } :rodata
    .hash : { *(.hash) } :rodata
    .gnu.hash : { *(.gnu.hash) } :rodata
    .rela.dyn : { *(.rela.*) } :rodata

    . = ALIGN(4096);
    .data.rel.ro : { *(.data.rel.ro .data.rel.ro.*) } :data
    .dynamic : { *(.dynamic) } :data :dynamic
    .got : { *(.got .got.*) } :data
    /* OSTD's absolute exception addresses need per-instance relocations. */
    .klet_fixups : ALIGN(8) {
        HIDDEN(__ex_table = .);
        KEEP(*(.klet_ex_table .ex_table))
        HIDDEN(__ex_table_end = .);
    } :data :fixups
    .data : {
        *(.data .data.*)
        . = ALIGN(8);
        HIDDEN(__sinit_array = .);
        KEEP(*(SORT_BY_INIT_PRIORITY(.init_array.*)))
        KEEP(*(.init_array))
        HIDDEN(__einit_array = .);
    } :data
    .cpu_local ALIGN(4096) : {
        HIDDEN(__cpu_local_start = .);
        *(.cpu_local)
        HIDDEN(__cpu_local_end = .);
        LONG(ALIGNOF(.cpu_local))
    } :data
    .bss (NOLOAD) : { *(.bss .bss.*) *(COMMON) } :data

    /* Keep unsupported sections so that garbage collection cannot hide them. */
    .unsupported : {
        KEEP(*(.tdata .tdata.* .tbss .tbss.*))
        KEEP(*(.preinit_array .preinit_array.*))
        KEEP(*(.fini_array .fini_array.* .ctors .ctors.* .dtors .dtors.*))
        KEEP(*(.init .fini))
    } :data
    ASSERT(SIZEOF(.unsupported) == 0, "kernelet images do not support TLS, preinit, or shutdown sections")
    ASSERT(. <= 0x1000000, "kernelet image exceeds the 16 MiB virtual span limit")

    /DISCARD/ : { *(.comment .note.GNU-stack .debug* .zdebug* .llvm*) }
}
