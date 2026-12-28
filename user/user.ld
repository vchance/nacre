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
    .rodata : { *(.rodata .rodata.*) } :rodata
    .rela.dyn : { *(.rela.*) } :rodata
    .dynsym : { *(.dynsym) } :rodata
    .dynstr : { *(.dynstr) } :rodata
    .hash : { *(.hash) } :rodata
    .gnu.hash : { *(.gnu.hash) } :rodata
    . = ALIGN(4K);
    .data.rel.ro : { *(.data.rel.ro .data.rel.ro.*) } :relro :gnurelro
    .got    : { *(.got .got.*) } :relro :gnurelro
    .dynamic : { *(.dynamic) } :relro :gnurelro :dynamic
    . = ALIGN(4K);
    .data   : { *(.data .data.*) } :data
    .bss    : { *(.bss .bss.*) *(COMMON) } :data
    /DISCARD/ : { *(.eh_frame*) *(.comment) }
}
