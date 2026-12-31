ENTRY(_start)

/* A program that needs shared libraries (docs/design-shared-libraries.md,
   stage 2): as user-c.ld, with the tables its calls of them go through. Read
   only once the starter has written them. */
PHDRS {
    text PT_LOAD FLAGS(5);
    rodata PT_LOAD FLAGS(4);
    relro PT_LOAD FLAGS(6);
    data PT_LOAD FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(4);
    gnurelro PT_GNU_RELRO FLAGS(4);
}
SECTIONS {
    . = 0x400000000000;
    .text   : { *(.text .text.*) *(.plt) *(.iplt) } :text
    . = ALIGN(4K);
    .rodata : { *(.rodata .rodata.*) } :rodata
    .rela.plt : { *(.rela.plt) } :rodata
    .rela.dyn : { *(.rela.*) } :rodata
    .dynsym : { *(.dynsym) } :rodata
    .dynstr : { *(.dynstr) } :rodata
    .hash : { *(.hash) } :rodata
    .gnu.version : { *(.gnu.version) } :rodata
    .gnu.version_r : { *(.gnu.version_r) } :rodata
    .gnu.version_d : { *(.gnu.version_d) } :rodata
    . = ALIGN(4K);
    .data.rel.ro : { *(.data.rel.ro .data.rel.ro.*) } :relro :gnurelro
    .got    : { *(.got .got.*) } :relro :gnurelro
    .got.plt : { *(.got.plt) } :relro :gnurelro
    .ctor_table : {
        . = ALIGN(8);
        PROVIDE_HIDDEN(__init_array_start = .);
        KEEP(*(SORT_BY_INIT_PRIORITY(.init_array.*))) KEEP(*(.init_array))
        PROVIDE_HIDDEN(__init_array_end = .);
        PROVIDE_HIDDEN(__fini_array_start = .);
        KEEP(*(SORT_BY_INIT_PRIORITY(.fini_array.*))) KEEP(*(.fini_array))
        PROVIDE_HIDDEN(__fini_array_end = .);
    } :relro :gnurelro
    .dynamic : { *(.dynamic) } :relro :gnurelro :dynamic
    . = ALIGN(4K);
    .data   : { *(.data .data.*) } :data
    .bss    : { *(.bss .bss.*) *(COMMON) } :data
    /DISCARD/ : { *(.eh_frame*) *(.comment) }
}
