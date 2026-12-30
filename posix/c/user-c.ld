ENTRY(_start)

/* Programs are position independent executables, linked at the start of
   program memory (`USER_BASE` in the kernel); a parent may load one at a slide
   from there (docs/design-aslr.md). The linker writes what each relocation
   gives at no slide into the bytes, so a program loaded as linked, as the root
   task is, needs nothing applied.

   Each group with its own permissions starts on a new page. What holds
   relocated addresses and is constant once loaded (`relro`) has a segment of
   its own, writable as a relocation's target must be and named by
   `PT_GNU_RELRO`: a loader maps it read-only. */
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
    .text   : { *(.text .text.*) } :text
    . = ALIGN(4K);
    .rodata : {
        /* "NACRE-C-PROGRAM": every program linked with C by this script holds
           it, whatever starts it, and no kernel image is made with one. */
        BYTE(0x4e) BYTE(0x41) BYTE(0x43) BYTE(0x52) BYTE(0x45)
        BYTE(0x2d) BYTE(0x43) BYTE(0x2d) BYTE(0x50) BYTE(0x52)
        BYTE(0x4f) BYTE(0x47) BYTE(0x52) BYTE(0x41) BYTE(0x4d)
        *(.rodata .rodata.*)
    } :rodata
    .rela.dyn : { *(.rela.*) } :rodata
    .dynsym : { *(.dynsym) } :rodata
    .dynstr : { *(.dynstr) } :rodata
    .hash : { *(.hash) } :rodata
    .gnu.hash : { *(.gnu.hash) } :rodata
    . = ALIGN(4K);
    .data.rel.ro : { *(.data.rel.ro .data.rel.ro.*) } :relro :gnurelro
    .got    : { *(.got .got.*) } :relro :gnurelro
    /* What C runs before and after `main`. The start code walks these: the
       loader refuses a program that asks it to (`DT_INIT_ARRAY`), so they are
       under another name. */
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
